//! The conversational feedback loop — asks report back.
//!
//! Theo's north-star interaction is the *back-and-forth*: he asks a persona in
//! chat to tweak the week, the family does the work, and he hears about it —
//! "on it", then "done, here's what changed". Before this module the pipeline
//! did the work **invisibly**: a 1:1 to Otto created a real task, but Theo then
//! heard nothing — no "they started", no "done", and his explicit "let me know
//! when they're done" had no mechanism to be honored. To him it looked like a
//! bug. This module closes that loop.
//!
//! # What lives here (pure + restart-safe)
//!
//! Everything is pure over injected inputs (the task's [`TaskOrigin`], its
//! status, an injected `now`) so the whole loop is unit-testable without a live
//! bot, clock, or graph:
//!
//! * **Origin** — [`TaskOrigin`] (defined in `graph`) is stamped on a task by
//!   the composer's task-creation path ([`extract_task_directive`] pulls the
//!   `TASK_CREATE:` tail out of a composed reply, mirroring the photo pipeline's
//!   `SHOPPING_UPDATE:` contract).
//! * **Lifecycle events** — [`LifecycleEvent`] (`Started` / `Done` / `Failed`),
//!   derived from a task's live status by [`event_for_task`].
//! * **The lines** — [`render_line`] composes the family-voice notification for
//!   each event, in the composing persona's voice ("Nora and Bruno are on it
//!   🍳" / "Done! …, the week's updated" / an honest, never-technical snag line).
//! * **Only say what is so** — work that broke off gets a few more chances
//!   (`house::again`), and the family hears nothing until the last one is gone:
//!   then this line goes out, and the owner is told the reason. [`failure_shape`]
//!   decides WHICH honest not-done line it is. Theo's 2026-07-24 pizza exchange is
//!   the regression: three rapid messages minted three tasks, dedupe abandoned two
//!   as duplicates, and each abandon spoke "Ran into a snag — I'll take another
//!   crack at it" to the family, when nothing had actually failed and the survivor
//!   landed the pizza. A duplicate-abandon is now **silent**.
//! * **"Are they done yet?"** — [`is_status_question`] + [`answer_status`]
//!   answer a status question from LIVE task state, not a generic chat turn.
//! * **"Let me know when…"** — [`is_follow_request`] + [`FOLLOW_ACK`] acknowledge
//!   an explicit follow request ("Will do — I'll ping you here.").
//! * **Pacing** — a lifecycle notification is offered to the daily-digest choke
//!   point as [`NudgeKind::Lifecycle`] / [`Urgency::TimeCritical`]: it fires
//!   standalone (a direct reply to an ask), but stays **capped** so a burst of
//!   asks can't flood the chat. [`lifecycle_tick`] wires exactly-once firing (a
//!   [`FiredLog`], keyed on `(task, event)`) to that pacing.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use chrono::NaiveDateTime;
use regex::Regex;

use crate::graph::{Status, Task, TaskOrigin, WorkGraph};
use crate::house::{questions, tasks};
use crate::notify::daily_digest::{DigestPolicy, DigestStore, Nudge, NudgeKind, Offer};
use crate::notify::reminder::{FiredLog, Outcome};

// ---------------------------------------------------------------------------
// Lifecycle events
// ---------------------------------------------------------------------------

/// A point in a conversational task's life worth reporting back to the human who
/// asked. Exactly the three the north-star interaction wants: *they started*,
/// *they're done*, and *it didn't work out*.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LifecycleEvent {
    /// The task was claimed / started — the "on it" heads-up.
    Started,
    /// The task finished — the payoff, with what changed.
    Done,
    /// The task failed / was abandoned — an honest, never-technical one-liner.
    Failed,
}

impl LifecycleEvent {
    /// Stable slug for the [`FiredLog`] / digest de-dupe id and the `--dry-run`
    /// seam.
    pub fn slug(self) -> &'static str {
        match self {
            LifecycleEvent::Started => "started",
            LifecycleEvent::Done => "done",
            LifecycleEvent::Failed => "failed",
        }
    }
}

/// The lifecycle event a task warrants — or `None` when it owes the family no
/// word, or no word yet.
///
/// `given_up` is the keeper's verdict (`house::again`): until it has tried for the
/// last time, work that broke off has not failed and simply goes on.
///
/// `PendingEval`/`PendingValidation` count as still-running (they follow a
/// `wg done` but the human's payoff should wait for the *real* `Done`), so they
/// map to `Started` — the human still deserves the "on it" if they haven't had
/// it, but never a premature "done".
pub fn event_for_task(task: &Task, given_up: bool) -> Option<LifecycleEvent> {
    match task.status {
        // Running, or still being resolved after a soft done/fail — the human
        // gets "on it" but never a premature "done"/"failed" while the gate runs.
        Status::InProgress
        | Status::PendingValidation
        | Status::PendingEval
        | Status::FailedPendingEval => Some(LifecycleEvent::Started),
        Status::Done => Some(LifecycleEvent::Done),
        Status::Failed | Status::Incomplete => given_up.then_some(LifecycleEvent::Failed),
        // Of sibling tasks minted from one exchange, the survivor speaks for all.
        Status::Abandoned => (!is_silent_duplicate(task)).then_some(LifecycleEvent::Failed),
        Status::Open | Status::Waiting | Status::Blocked => None,
    }
}

/// The same for everything that came out of the task: a helper may need an answer first, or hand
/// part of it on. To whoever asked it is all one request, and it is done when no helper has
/// anything left to do for it. A question alone does not hold it up: it has reached its person.
pub fn event_for_request(
    task: &Task,
    graph: &WorkGraph,
    given_up: &BTreeSet<String>,
) -> Option<LifecycleEvent> {
    let event = event_for_task(task, given_up.contains(&task.id))?;
    if event != LifecycleEvent::Done {
        return Some(event);
    }
    let mut broke_off = false;
    for part in tasks::came_out_of(graph, task) {
        match part.status {
            Status::Done | Status::Abandoned => {}
            Status::Failed | Status::Incomplete if given_up.contains(&part.id) => broke_off = true,
            _ if questions::waits_for_person(part) => {}
            _ => return Some(LifecycleEvent::Started),
        }
    }
    Some(if broke_off {
        LifecycleEvent::Failed
    } else {
        LifecycleEvent::Done
    })
}

// ---------------------------------------------------------------------------
// The shape of a not-done outcome
// ---------------------------------------------------------------------------

/// WHY a task is not done — which decides what the family may honestly be told.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureShape {
    /// It failed, and the last attempt is over.
    Final,
    /// Genuinely dropped work: abandoned for a reason that is NOT "duplicate of
    /// something else". The family is invited to ask again.
    Dropped,
    /// Abandoned as a duplicate of a surviving sibling. The family hears NOTHING:
    /// the survivor's own `Done` line is the whole story.
    Duplicate,
}

/// Reason substrings that mark an abandon as *"this ask is already being handled
/// by another task"* rather than dropped work. Matched case-insensitively as
/// substrings so every writer of the reason is covered: the live
/// consolidation prose ("Duplicate of update-saturday-dinner-plan-to — the
/// Telegram listener created three tasks…"), the intent-ledger wording
/// ("duplicate intent, task X already exists"), and hyphenated/short forms.
const DUPLICATE_ABANDON_MARKERS: &[&str] = &[
    "duplicate of",
    "duplicate-of",
    "duplicate intent",
    "dupe of",
    "dup of",
    "consolidated into",
    "superseded by",
    "already covered by",
];

/// Whether an abandon `reason` marks the task as a duplicate of a surviving
/// sibling — the abandon the family must never hear about.
pub fn is_duplicate_abandon_reason(reason: Option<&str>) -> bool {
    let Some(r) = reason else { return false };
    let low = r.to_ascii_lowercase();
    DUPLICATE_ABANDON_MARKERS.iter().any(|m| low.contains(m))
}

/// Whether `task` is an abandoned duplicate — i.e. owes the family total
/// silence. `superseded_by` counts too: `wg abandon --superseded-by <survivor>`
/// records the same fact structurally.
pub fn is_silent_duplicate(task: &Task) -> bool {
    if task.status != Status::Abandoned {
        return false;
    }
    if !task.superseded_by.is_empty() {
        return true;
    }
    is_duplicate_abandon_reason(task.failure_reason.as_deref())
}

/// The honest shape of `task`'s not-done outcome (see [`FailureShape`]).
pub fn failure_shape(task: &Task) -> FailureShape {
    if task.status != Status::Abandoned {
        FailureShape::Final
    } else if is_silent_duplicate(task) {
        FailureShape::Duplicate
    } else {
        FailureShape::Dropped
    }
}

// ---------------------------------------------------------------------------
// The composer's task-creation tail (`TASK_CREATE:`)
// ---------------------------------------------------------------------------

/// The machine directive a composing persona appends, on its own final line,
/// when a conversational turn should create a task — the twin of the photo
/// pipeline's `SHOPPING_UPDATE:` tail. The warm family-voice reply and the
/// machine directive travel together in one composed message; the directive is
/// parsed out and stripped so the human only ever sees the reply.
pub const TASK_CREATE_MARKER: &str = "TASK_CREATE:";

/// A composed reply split into the human-facing text and an optional task the
/// turn asked to create.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskDirective {
    /// The reply with any `TASK_CREATE:` line removed and trailing space trimmed.
    pub reply: String,
    /// The task title the turn asked to create, if the tail was present and
    /// non-empty.
    pub title: Option<String>,
    /// The house's own questions that this turn answered (see `house::questions`).
    pub answers: Vec<(String, String)>,
}

/// Split a composed reply into its human-facing text and an optional
/// `TASK_CREATE:` directive. Case-insensitive on the marker; the directive must
/// be on its own line. When no (or an empty) directive is present, `title` is
/// `None` and `reply` is the input trimmed.
pub fn extract_task_directive(reply: &str) -> TaskDirective {
    let mut kept: Vec<&str> = Vec::new();
    let mut title: Option<String> = None;
    let mut answers = Vec::new();
    for line in reply.lines() {
        let trimmed = line.trim();
        if let Some(answer) = crate::house::questions::read_marker(trimmed) {
            answers.push(answer);
            continue;
        }
        if trimmed
            .to_ascii_lowercase()
            .starts_with(&TASK_CREATE_MARKER.to_ascii_lowercase())
        {
            let rest = trimmed[TASK_CREATE_MARKER.len()..].trim();
            if !rest.is_empty() {
                title = Some(rest.to_string());
            }
            continue; // never echo the directive to the human
        }
        kept.push(line);
    }
    TaskDirective {
        reply: kept.join("\n").trim().to_string(),
        title,
        answers,
    }
}

/// Derive a stable, readable task id from a `TASK_CREATE:` title — a slug of up
/// to five words — de-duplicated against the graph via `exists` (append `-2`,
/// `-3`, … until free). Mirrors the shape `wg add` produces so a
/// conversationally-created task reads like any other.
pub fn derive_task_id(title: &str, exists: impl Fn(&str) -> bool) -> String {
    let slug: String = title
        .to_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .take(5)
        .collect::<Vec<_>>()
        .join("-");
    let base = if slug.is_empty() {
        "chat-task".to_string()
    } else {
        slug
    };
    if !exists(&base) {
        return base;
    }
    let mut n = 2;
    loop {
        let candidate = format!("{base}-{n}");
        if !exists(&candidate) {
            return candidate;
        }
        n += 1;
    }
}

// ---------------------------------------------------------------------------
// Rendering the family-voice lines
// ---------------------------------------------------------------------------

/// The family-voice gate for a lifecycle NAME: is `name` a plausible persona /
/// human display name, safe to speak in the family group?
///
/// Lifecycle lines address the family in plain voice — "Bruno's on it" — and
/// must NEVER leak a raw worker id, task id, or content hash. The 7:20 taco run
/// composed "Agent-2972 is on it" because the worker's agency id
/// (`agent-2972`) slipped through as a "name". This gate is the hard backstop:
/// the composer only ever renders a name that passes it, falling back to the
/// owning persona (or a name-free "On it") otherwise. Rejects, in order:
/// * an `agent-…` worker id (the exact leak);
/// * anything containing a digit — machine ids, `task-3`, hashes, `w29`;
/// * a long hex run (a content hash even with no digits, e.g. `deadbeefcafe`);
/// * an underscore (an id separator, never name punctuation);
/// * a multi-segment kebab slug (`morning-taco-bugs` — a task id, not a name);
/// * anything with no letter, empty, or absurdly long.
pub fn is_family_safe_name(name: &str) -> bool {
    let n = name.trim();
    if n.is_empty() || n.len() > 24 {
        return false;
    }
    let low = n.to_ascii_lowercase();
    // The exact leak: an `agent-<n>` worker id.
    if low.starts_with("agent-") {
        return false;
    }
    // Any digit marks a machine id / task-N / week code / hash — never a name.
    if n.chars().any(|c| c.is_ascii_digit()) {
        return false;
    }
    // A long all-hex token is a content hash even without digits.
    if n.len() >= 12 && n.chars().all(|c| c.is_ascii_hexdigit()) {
        return false;
    }
    // Underscores are id separators; a multi-hyphen kebab string is a task slug.
    if n.contains('_') || n.matches('-').count() >= 2 {
        return false;
    }
    // Must actually contain a letter to be a spoken name.
    n.chars().any(|c| c.is_ascii_alphabetic())
}

/// Title-case a single lowercase roster token for display ("otto" → "Otto").
fn pretty(name: &str) -> String {
    let mut chars = name.trim().chars();
    match chars.next() {
        Some(c) => c.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// Join worker names naturally: `["nora"]` → "Nora"; `["nora","bruno"]` →
/// "Nora and Bruno"; `["nora","bruno","mira"]` → "Nora, Bruno and Mira".
fn join_names(names: &[String]) -> String {
    let pretties: Vec<String> = names
        .iter()
        .map(|n| pretty(n))
        .filter(|n| !n.is_empty())
        .collect();
    match pretties.len() {
        0 => String::new(),
        1 => pretties[0].clone(),
        _ => {
            let (last, head) = pretties.split_last().unwrap();
            format!("{} and {}", head.join(", "), last)
        }
    }
}

/// The honest line for a failure with NO retry behind it: no promise, but the
/// ask is not silently dropped either — the keeper tells the owner the reason
/// (`house::again`).
pub const FAILED_FINAL_LINE: &str =
    "That didn't work out — I've flagged it so it isn't forgotten 🙏";

/// The honest line for genuinely dropped work (a non-duplicate abandon): no
/// retry claim, and the family is told how to get it back.
pub const ABANDON_DROPPED_LINE: &str =
    "I couldn't finish that one — ask me again if you still want it 🙏";

/// Compose the family-voice notification for `event`, in the origin persona's
/// voice — or `None` when the family owes silence.
///
/// * `Started` — "Nora and Bruno are on it" when the workers are known, else
///   the composing persona's own "on it". The sign that closes it is not part of this
///   line: [`LifecycleInput::render`] adds the one of whoever is at work.
/// * `Done` — "Done! {what changed}" when a change summary was recorded, else a
///   warm generic completion.
/// * `Failed` — an honest, never-technical one-liner chosen by `failure`:
///   [`FailureShape::Final`] gets [`FAILED_FINAL_LINE`];
///   [`FailureShape::Dropped`] gets [`ABANDON_DROPPED_LINE`]; and
///   [`FailureShape::Duplicate`] gets **`None`** — a consolidated sibling is not
///   news the family should ever receive.
///
/// `workers` are the persona names doing the work (from the task's assignee, at
/// notification time); `summary` is the family-voice "what changed" line.
pub fn render_line(
    origin: &TaskOrigin,
    event: LifecycleEvent,
    workers: &[String],
    summary: Option<&str>,
    failure: FailureShape,
) -> Option<String> {
    Some(match event {
        LifecycleEvent::Started => {
            // FAMILY-VOICE GATE (morning-taco-bugs): speak only names that pass
            // [`is_family_safe_name`]. A raw worker id ("agent-2972") is dropped
            // here so it can never reach the family as "Agent-2972 is on it";
            // the line falls back to the OWNING PERSONA's name, or a name-free
            // "On it" when even that is not a speakable name.
            let safe: Vec<String> = workers
                .iter()
                .filter(|w| is_family_safe_name(w))
                .cloned()
                .collect();
            if safe.is_empty() {
                let persona = origin.persona.trim();
                if is_family_safe_name(persona) {
                    format!("{}'s on it", pretty(persona))
                } else {
                    "On it".to_string()
                }
            } else {
                let names = join_names(&safe);
                let is_are = if safe.len() > 1 { "are" } else { "is" };
                format!("{names} {is_are} on it")
            }
        }
        LifecycleEvent::Done => match summary.map(str::trim).filter(|s| !s.is_empty()) {
            Some(s) => {
                let s = cap_summary(s);
                let s = s.trim_end_matches(['.', ' ']);
                format!("Done! {s} ✅")
            }
            None => "All done — that's sorted ✅".to_string(),
        },
        LifecycleEvent::Failed => match failure {
            // A duplicate-abandon is not news: the survivor speaks for the ask.
            FailureShape::Duplicate => return None,
            FailureShape::Final => FAILED_FINAL_LINE.to_string(),
            FailureShape::Dropped => ABANDON_DROPPED_LINE.to_string(),
        },
    })
}

// ---------------------------------------------------------------------------
// "Are they done yet?" — answering a status question from live state
// ---------------------------------------------------------------------------

/// A curated set of phrases that signal a human is asking about the *progress*
/// of something they asked for, not making small talk. Matched
/// case-insensitively as substrings so "is it done yet?" and "any news on the
/// week?" both trip it, while ordinary chat ("dinner's done") does not (that
/// needs "done yet" / a progress cue).
const STATUS_CUES: &[&str] = &[
    "done yet",
    "they done",
    "it done",
    "are they done",
    "is it done",
    "did they finish",
    "did they do it",
    "finished yet",
    "ready yet",
    "any update",
    "any news",
    "how's it going",
    "hows it going",
    "how is it going",
    "how's that going",
    "hows that going",
    "what's the status",
    "whats the status",
    "any progress",
];

/// Whether `message` reads like a "are they done yet?" status check. The
/// composer uses this — together with the sender having recent origin-stamped
/// tasks — to answer from live graph state instead of a generic chat turn.
pub fn is_status_question(message: &str) -> bool {
    let low = message.to_ascii_lowercase();
    STATUS_CUES.iter().any(|cue| low.contains(cue))
}

/// A lightweight, test-friendly snapshot of one origin-stamped task's state —
/// enough to answer a status question without constructing a full [`Task`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskState {
    /// Family-facing description of the ask (e.g. "tweak this week's meals").
    pub what: String,
    /// The lifecycle stage, or `None` while still queued (Open/Waiting) — or
    /// while owing silence (a duplicate-abandon; see `shape`).
    pub event: Option<LifecycleEvent>,
    /// The "what changed" summary, when the task is done and recorded one.
    pub summary: Option<String>,
    /// For a not-done task, WHY — so a status answer skips a consolidated duplicate
    /// entirely. `None` for a task that is running or done.
    pub shape: Option<FailureShape>,
}

impl TaskState {
    /// Derive a status snapshot from a live task and its lifecycle stage
    /// ([`event_for_request`]): its human-facing ask, any recorded change summary,
    /// and — when it is not done — the honest [`FailureShape`] of that outcome.
    pub fn from_task(task: &Task, event: Option<LifecycleEvent>) -> Self {
        let shape = match task.status {
            Status::Failed | Status::Abandoned | Status::Incomplete => Some(failure_shape(task)),
            _ => None,
        };
        Self {
            what: task_what(task),
            event,
            summary: event.and_then(|e| summary_with_fallback(task, e)),
            shape,
        }
    }
}

/// Answer a "are they done yet?" question from the requester's live task states.
/// Returns `None` when there is nothing to report (no origin tasks), so the
/// caller falls back to an ordinary chat turn.
///
/// The answer is family-voice and honest about the mix: still-queued, in
/// progress, and done are each reported plainly, newest concerns first.
pub fn answer_status(states: &[TaskState]) -> Option<String> {
    if states.is_empty() {
        return None;
    }
    let mut done: Vec<&TaskState> = Vec::new();
    let mut running: Vec<&TaskState> = Vec::new();
    let mut queued: Vec<&TaskState> = Vec::new();
    let mut failed: Vec<&TaskState> = Vec::new();
    for st in states {
        // A consolidated duplicate is not part of the answer at all — the
        // survivor's own state is what the human is asking about.
        if st.shape == Some(FailureShape::Duplicate) {
            continue;
        }
        match st.event {
            Some(LifecycleEvent::Done) => done.push(st),
            Some(LifecycleEvent::Started) => running.push(st),
            Some(LifecycleEvent::Failed) => failed.push(st),
            None => queued.push(st),
        }
    }

    let mut parts: Vec<String> = Vec::new();
    if !running.is_empty() {
        parts.push(format!(
            "They're on it now ({}) — I'll ping you the moment it's done.",
            list_whats(&running)
        ));
    }
    if !queued.is_empty() {
        parts.push(format!(
            "{} queued up — they'll get to it shortly.",
            cap_first(&list_whats(&queued))
        ));
    }
    if !done.is_empty() {
        let payoff = done
            .iter()
            .find_map(|st| st.summary.as_deref())
            .map(|s| format!(": {}", s.trim_end_matches(['.', ' '])))
            .unwrap_or_default();
        parts.push(format!("All done{payoff} ✅"));
    }
    if !failed.is_empty() {
        parts.push(
            "One of them didn't work out — I've flagged it so it isn't forgotten 🙏".to_string(),
        );
    }
    if parts.is_empty() {
        // Everything on file was silent (e.g. only consolidated duplicates) —
        // nothing to report, so the caller falls back to an ordinary chat turn.
        return None;
    }
    Some(parts.join(" "))
}

fn list_whats(states: &[&TaskState]) -> String {
    let whats: Vec<String> = states.iter().map(|s| s.what.clone()).collect();
    whats.join(", ")
}

fn cap_first(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) => c.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

// ---------------------------------------------------------------------------
// "Let me know when…" — acknowledging an explicit follow request
// ---------------------------------------------------------------------------

/// Phrases that register an explicit "keep me posted" intent. The payoff is
/// already guaranteed by the Done notification (2b); the composer only needs to
/// *acknowledge* the request so the human knows it was heard.
const FOLLOW_CUES: &[&str] = &[
    "let me know when",
    "let me know once",
    "let me know how it goes",
    "tell me when",
    "ping me when",
    "keep me posted",
    "keep me updated",
    "text me when",
    "message me when",
];

/// Whether `message` explicitly asks to be told when the work is done.
pub fn is_follow_request(message: &str) -> bool {
    let low = message.to_ascii_lowercase();
    FOLLOW_CUES.iter().any(|cue| low.contains(cue))
}

/// The acknowledgement for a "let me know when…" request — the composer appends
/// it so the human's ask is honored out loud.
pub const FOLLOW_ACK: &str = "Will do — I'll ping you here when it's done.";

// ---------------------------------------------------------------------------
// Summaries + human-facing "what" from a task
// ---------------------------------------------------------------------------

/// The log-message prefix a worker uses to record the family-voice "what
/// changed" line for the Done payoff, e.g.
/// `wg log <task> "LIFECYCLE_SUMMARY: Carbonara Wednesday, eggs Tuesday…"`.
/// Kept out of band from the technical breadcrumbs so the payoff stays warm.
pub const SUMMARY_LOG_PREFIX: &str = "LIFECYCLE_SUMMARY:";

/// Strict upper bound (characters) on the "what changed" payoff line. A composed
/// or worker-recorded summary can run long; the Done ping is a one-liner, so both
/// the recorded summary and the title-derived fallback are capped to this before
/// they land in the message. Keeps a chatty summary from ballooning the reply.
pub const SUMMARY_MAX_CHARS: usize = 160;

/// Trim a "what changed" summary to [`SUMMARY_MAX_CHARS`], cutting on a word
/// boundary and appending an ellipsis when it overflows. A single over-long word
/// is hard-cut. Short summaries pass through untouched.
fn cap_summary(s: &str) -> String {
    let s = s.trim();
    if s.chars().count() <= SUMMARY_MAX_CHARS {
        return s.to_string();
    }
    let mut out = String::new();
    for word in s.split_whitespace() {
        // Reserve one char for the trailing ellipsis, one for the joining space.
        if out.chars().count() + word.chars().count() + 2 > SUMMARY_MAX_CHARS {
            break;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    if out.is_empty() {
        // A single very long word with no boundary to cut on — hard-truncate.
        out = s.chars().take(SUMMARY_MAX_CHARS - 1).collect();
    }
    format!("{}…", out.trim_end_matches([',', ' ', '—', '-']))
}

/// A last-resort "what changed" line derived from the task title, for when the
/// worker recorded no `LIFECYCLE_SUMMARY:`. Not as polished as a one-shot-composed
/// line, but a specific echo of the request ("Add Thursday dinner: grilled tofu")
/// beats the bare generic "that's sorted" — which is exactly the gap the first
/// live report-back exposed. Humanizes the id-ish title and enforces the cap.
pub fn fallback_summary_from_title(title: &str) -> Option<String> {
    let human = title.trim().replace('-', " ");
    let human = human.trim();
    // A task the house made itself, because a helper promised and filed nothing, is titled
    // for the helpers. The family hears what they asked for: "Done! Add a green salad to
    // Monday dinner ✅", and no longer "Done! Follow up on chat request: add a green …".
    let asked = human.strip_prefix(crate::notify::parity::FALLBACK_TITLE_PREFIX);
    let human = asked.map_or(human, str::trim);
    if human.is_empty() || (asked.is_some() && human == "chat request") {
        return None;
    }
    // FAMILY-VOICE GATE ON THE TITLE (see DEV_TICKET_SIGNALS). A title that reads like a
    // ticket is not an echo of anything the family asked for, so the Done line falls back
    // to the warm generic rather than reading engineering prose back to them.
    if reads_like_a_dev_ticket(human) || crate::notify::grounding::has_ops_jargon(human) {
        return None;
    }
    // Setting a reminder is not reminding anybody yet.
    let later = human.strip_prefix("Remind ");
    if let Some(what) = later.or_else(|| human.strip_prefix("remind ")) {
        return Some(cap_summary(&format!("I'll remind {what}")));
    }
    Some(cap_summary(&cap_first(human)))
}

/// Machine prose in a TITLE — the shapes that mean "a developer filed this", not
/// "the house did this for you".
///
/// A worker-recorded `LIFECYCLE_SUMMARY:` is composed FOR the family. A title is
/// whatever filed the task, and on 2026-08-19 that was a bug report: the family said
/// "I have to pick up the kids, can you tell this to the developer", a task was filed
/// as *"Report Casa calendar sync issue — user has standing kids pickup obligation not
/// reflected in system"*, and the Done ping read that sentence back to them on Telegram,
/// verbatim, as though it were news about their week.
///
/// Note what does NOT catch it, which is why this list exists at all:
/// [`crate::notify::grounding::has_ops_jargon`] has no signal in that sentence, and
/// `has_infra_narration` requires an article before "system". So the shape is named
/// directly: the third-person "user" (a family member is *you*, or a name — never a
/// user), a bare "in system", ticket vocabulary, and the "not reflected/wired/surfaced"
/// complaint form. Deliberately narrow: a false positive costs one specific echo and
/// still says something true, while a false negative speaks engineering to the family.
static DEV_TICKET_SIGNALS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"(?i)\busers?\b",
        r"(?i)\b(?:in|to|from|by)\s+system\b",
        r"(?i)\b(?:the|our|this|that)\s+system\b",
        r"(?i)\b(?:bug|regression|repro|traceback|stack\s*trace|codebase|refactor|endpoint|payload|schema|parser|classifier|API|CLI|SDK)\b",
        r"(?i)\bunit\s+test|\btest\s+suite\b|\bpull\s+request\b|\bcommit\b|\brollback\b",
        r"(?i)\b(?:sync|integration|parsing|classification|routing|rendering)\s+(?:issue|bug|error|failure|problem)\b",
        r"(?i)\breport\s+\S+\s+(?:issue|bug|problem|failure)\b",
        r"(?i)\bnot\s+(?:reflected|surfaced|wired|propagated|persisted|honou?red\s+by)\b",
        r"(?i)\bdevelopers?\b|\bdev\s+(?:task|ticket|lane)\b",
        r"(?i)\bP[0-4]\b",
    ]
    .into_iter()
    .map(|pattern| Regex::new(pattern).expect("valid dev-ticket regex"))
    .collect()
});

/// True when `title` reads like an engineering ticket rather than a family request.
pub fn reads_like_a_dev_ticket(title: &str) -> bool {
    DEV_TICKET_SIGNALS.iter().any(|re| re.is_match(title))
}

/// The "what changed" summary to attach to a Done payoff: a worker-recorded
/// `LIFECYCLE_SUMMARY:` when present (the composed, warmest line), else a
/// title-derived fallback so the Done message is never the bare generic. Only
/// Done events get the fallback — a Started/Failed line never quotes the title.
fn summary_with_fallback(task: &Task, event: LifecycleEvent) -> Option<String> {
    if let Some(recorded) = summary_for_task(task) {
        return Some(recorded);
    }
    if event == LifecycleEvent::Done {
        return fallback_summary_from_title(&task.title);
    }
    None
}

/// Extract the family-voice change summary a worker recorded via a
/// `LIFECYCLE_SUMMARY:` log line, if any (the most recent one wins).
pub fn summary_for_task(task: &Task) -> Option<String> {
    task.log
        .iter()
        .rev()
        .find_map(|entry| {
            let msg = entry.message.trim();
            msg.strip_prefix(SUMMARY_LOG_PREFIX)
                .map(|rest| rest.trim().to_string())
        })
        .filter(|s| !s.is_empty())
}

/// A short, human-facing description of what the task is *about*, for status
/// answers. Prefers the task title, humanized (dashes → spaces, id-ish suffixes
/// left as-is is fine for a family read).
pub fn task_what(task: &Task) -> String {
    let t = task.title.trim();
    if t.is_empty() {
        return "your request".to_string();
    }
    t.replace('-', " ")
}

// ---------------------------------------------------------------------------
// Pacing: offer a lifecycle notification to the daily-digest choke point
// ---------------------------------------------------------------------------

/// The exactly-once / pacing id for a `(task, event)` notification. The same
/// pair always derives the same id, so both the [`FiredLog`] and the digest
/// `seen` set fire it at most once.
pub fn notification_id(task_id: &str, event: LifecycleEvent) -> String {
    format!("lifecycle:{task_id}:{}", event.slug())
}

/// Whether this went out already. "Done!" is the last word: nothing that comes out of the task
/// later takes it back.
fn has_been_told(task_id: &str, event: LifecycleEvent, fired: impl Fn(&str) -> bool) -> bool {
    [event, LifecycleEvent::Done]
        .iter()
        .any(|e| fired(&notification_id(task_id, *e)))
}

/// A task whose current lifecycle event still owes a report-back — the unit the
/// coordinator's transition trigger works in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingFire {
    pub task_id: String,
    pub event: LifecycleEvent,
    /// The exactly-once id ([`notification_id`]) this fire would record.
    pub notification_id: String,
}

/// Scan the task list for origin-stamped ones whose *current* lifecycle event has not
/// yet been fired and which have someone to report back to. This is the cheap,
/// in-tick gate the coordinator runs on every poll: a report-back is only fired
/// when this returns something, so
///
/// * **non-origin tasks → silence** (no `origin` stamp → skipped),
/// * **unaddressed origins → silence** (empty `requester` → skipped, matching
///   [`lifecycle_tick`], so a task with no one to reach can't spin the trigger),
/// * **work that will be tried again → silence** (not in `given_up`),
/// * **already-reported events → silence** ([`has_been_told`]),
///
/// and the trigger stays idle until a genuine start/done/fail transition lands.
/// `already_fired` is the caller's view of the [`FiredLog`]
/// (`|id| log.contains(id)`), so this predicts exactly what [`lifecycle_tick`]
/// would fire without touching any state.
pub fn pending_fires(
    graph: &WorkGraph,
    given_up: &BTreeSet<String>,
    already_fired: impl Fn(&str) -> bool,
) -> Vec<PendingFire> {
    let mut out = Vec::new();
    for task in graph.tasks() {
        let Some(origin) = tasks::asked_in(graph, task) else {
            continue; // not conversational — nothing to report back
        };
        if origin.requester.trim().is_empty() {
            continue; // no one to reach
        }
        let Some(event) = event_for_request(task, graph, given_up) else {
            continue; // still queued — owes nothing yet
        };
        if has_been_told(&task.id, event, &already_fired) {
            continue;
        }
        out.push(PendingFire {
            task_id: task.id.clone(),
            event,
            notification_id: notification_id(&task.id, event),
        });
    }
    out
}

/// Build the pacing [`Nudge`] for a rendered lifecycle notification: time-critical
/// (a direct reply to an ask) but capped, addressed to the requester.
pub fn to_nudge(
    task_id: &str,
    event: LifecycleEvent,
    origin: &TaskOrigin,
    text: &str,
    now: NaiveDateTime,
) -> Nudge {
    Nudge::time_critical(
        notification_id(task_id, event),
        origin.requester.clone(),
        NudgeKind::Lifecycle,
        now,
        text,
    )
}

// ---------------------------------------------------------------------------
// The tick: exactly-once firing wired to pacing
// ---------------------------------------------------------------------------

/// One task's live lifecycle input to the [`lifecycle_tick`]: its id, where it
/// came from, the event its status warrants, who is doing the work, and any
/// recorded change summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LifecycleInput {
    pub task_id: String,
    pub origin: TaskOrigin,
    pub event: LifecycleEvent,
    pub workers: Vec<String>,
    pub summary: Option<String>,
    /// For a `Failed` event, the honest shape of the outcome — which line may be
    /// spoken, and whether one may be spoken at all. Irrelevant for `Started`/`Done`.
    pub failure: FailureShape,
    /// The sign of whoever is at work, their emoji in household.toml, which closes the
    /// "on it" line. Empty: the line has none. It used to be a frying pan for everybody,
    /// also for the helper who keeps the calendar.
    pub sign: String,
}

impl LifecycleInput {
    /// Build the input for a task that was asked for in the chat `origin` (from
    /// [`tasks::asked_in`]), or `None` when it owes no notification yet (`event`, from
    /// [`event_for_request`]). `workers` are the helpers doing the work; without one it
    /// is the helper of that chat.
    pub fn from_task(
        task: &Task,
        origin: TaskOrigin,
        event: Option<LifecycleEvent>,
        workers: Vec<String>,
    ) -> Option<Self> {
        let event = event?;
        Some(Self {
            task_id: task.id.clone(),
            origin,
            event,
            workers,
            summary: summary_with_fallback(task, event),
            failure: failure_shape(task),
            sign: String::new(),
        })
    }

    /// The same, with the sign of whoever is at work.
    pub fn signed(mut self, sign: impl Into<String>) -> Self {
        self.sign = sign.into();
        self
    }

    /// The rendered family-voice line for this input, or `None` when it owes
    /// silence.
    pub fn render(&self) -> Option<String> {
        let line = render_line(
            &self.origin,
            self.event,
            &self.workers,
            self.summary.as_deref(),
            self.failure,
        )?;
        let sign = self.sign.trim();
        Some(
            if self.event == LifecycleEvent::Started && !sign.is_empty() {
                format!("{line} {sign}")
            } else {
                line
            },
        )
    }
}

/// One notification the tick decided to deliver: where it goes, as whom, and the
/// text. Produced for both dry-run (printed) and real (sent) firing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LifecycleFire {
    pub task_id: String,
    pub event: LifecycleEvent,
    pub origin: TaskOrigin,
    pub text: String,
}

/// The outcome of a lifecycle tick over a set of origin-stamped tasks.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LifecycleTickResult {
    /// Notifications to deliver standalone now (under the cap).
    pub fired: Vec<LifecycleFire>,
    /// `(task, event)` notifications skipped because the pacing cap was spent —
    /// folded into the next digest rather than piling on standalone pings.
    pub capped: Vec<LifecycleFire>,
}

/// Scan `inputs`, firing each not-yet-sent `(task, event)` notification exactly
/// once, paced through the daily-digest choke point.
///
/// Restart-safe: an id is recorded in `log` **before** it would be sent (the
/// caller persists `log`/`store` after this returns, then delivers `fired`), so
/// a crash between record and send at worst drops a single notification rather
/// than duplicating it — mirroring the reminder/errand engines.
///
/// * Already in `log` → skipped (exactly-once).
/// * Under the per-person cap → [`LifecycleTickResult::fired`], recorded `Sent`.
/// * Over the cap → [`LifecycleTickResult::capped`], recorded `Sent` too (it was
///   handled — folded into the digest by the pacing layer — so it never re-fires).
/// * Owing silence (a duplicate-abandon that reached here anyway) → skipped
///   WITHOUT recording, so nothing is fired and nothing is falsely marked sent.
pub fn lifecycle_tick(
    inputs: &[LifecycleInput],
    log: &mut FiredLog,
    store: &mut DigestStore,
    now: NaiveDateTime,
    policy: &DigestPolicy,
) -> LifecycleTickResult {
    let mut result = LifecycleTickResult::default();
    for input in inputs {
        if input.origin.requester.trim().is_empty() {
            // No one to report back to — nothing to pace or fire.
            continue;
        }
        // SILENCE FIRST (the pizza regression): a duplicate-abandon renders to
        // nothing, and must not be recorded as handled either — the survivor owns
        // the conversation, and if this task is later genuinely resolved the
        // event that matters is still free to fire.
        let Some(text) = input.render() else {
            continue;
        };

        let id = notification_id(&input.task_id, input.event);
        if has_been_told(&input.task_id, input.event, |id| log.contains(id)) {
            continue;
        }
        let nudge = to_nudge(&input.task_id, input.event, &input.origin, &text, now);
        let fire = LifecycleFire {
            task_id: input.task_id.clone(),
            event: input.event,
            origin: input.origin.clone(),
            text: text.clone(),
        };
        match store.offer(&nudge, now, policy) {
            Offer::SendNow(_) => {
                log.record(&id, now, Outcome::OnTime);
                result.fired.push(fire);
            }
            Offer::Queued { .. } => {
                // Cap spent — the pacing layer folded it into the digest. Record
                // it as handled so we never re-offer the same (task, event).
                log.record(&id, now, Outcome::OnTime);
                result.capped.push(fire);
            }
            // Not yet due can't happen (due == now); a duplicate means another
            // path already handled it — record so our FiredLog agrees.
            Offer::Pending | Offer::Duplicate => {
                log.record(&id, now, Outcome::OnTime);
            }
        }
    }
    result
}

/// Format a single lifecycle notification for the `wg telegram lifecycle
/// --dry-run <task>` seam: what would be sent, where, and as whom.
pub fn dry_run_line(fire: &LifecycleFire) -> String {
    let bot = fire
        .origin
        .bot_id
        .as_deref()
        .unwrap_or(&fire.origin.persona);
    format!(
        "[dry-run] {} → chat {} via bot '{}' as '{}': {}",
        fire.event.slug(),
        fire.origin.chat_id,
        bot,
        fire.origin.persona,
        fire.text,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{HouseholdTask, LogEntry, Node, OriginChannel, WaitCondition, WaitSpec};

    fn origin() -> TaskOrigin {
        TaskOrigin::new(
            OriginChannel::TelegramDirect,
            "12345",
            "Theo",
            "otto",
            Some("otto".to_string()),
        )
    }

    fn now() -> NaiveDateTime {
        NaiveDateTime::parse_from_str("2026-07-13T12:58:00", "%Y-%m-%dT%H:%M:%S").unwrap()
    }

    fn task_with(id: &str, status: Status) -> Task {
        Task {
            id: id.to_string(),
            title: "tweak w29 meals".to_string(),
            status,
            ..Default::default()
        }
        .with_family_origin(&origin())
    }

    // -- origin round-trips through serde (its tags survive save/load) ---------

    #[test]
    fn lifecycle_origin_round_trips_through_json() {
        let t = task_with("tweak-w29-meals", Status::Open);
        let json = serde_json::to_string(&t).unwrap();
        assert!(
            json.contains("casa:channel=telegram-1:1"),
            "channel label: {json}"
        );
        let back: Task = serde_json::from_str(&json).unwrap();
        assert_eq!(back.family_origin(), Some(origin()));
    }

    #[test]
    fn lifecycle_origin_absent_serializes_nothing() {
        let mut t = task_with("x", Status::Open);
        t.tags.clear();
        let json = serde_json::to_string(&t).unwrap();
        assert!(
            !json.contains("casa:"),
            "no household tag when unstamped: {json}"
        );
    }

    /// The task list of a house that has only these.
    fn house_with(tasks: &[&Task]) -> WorkGraph {
        let mut graph = WorkGraph::new();
        for task in tasks {
            graph.add_node(Node::Task((*task).clone()));
        }
        graph
    }

    fn input_for(task: &Task, given_up: bool, workers: Vec<String>) -> Option<LifecycleInput> {
        let event = event_for_task(task, given_up);
        LifecycleInput::from_task(task, task.family_origin()?, event, workers)
    }

    fn state_of(task: &Task, given_up: bool) -> TaskState {
        TaskState::from_task(task, event_for_task(task, given_up))
    }

    // -- event derivation from status -----------------------------------------

    #[test]
    fn lifecycle_event_derives_from_status() {
        let event = |status| event_for_task(&task_with("t", status), false);
        assert_eq!(event(Status::Open), None);
        assert_eq!(event(Status::Waiting), None);
        assert_eq!(event(Status::InProgress), Some(LifecycleEvent::Started));
        assert_eq!(
            event(Status::PendingEval),
            Some(LifecycleEvent::Started),
            "soft-done must not fire a premature 'done'"
        );
        assert_eq!(event(Status::Done), Some(LifecycleEvent::Done));
        assert_eq!(event(Status::Abandoned), Some(LifecycleEvent::Failed));
    }

    #[test]
    fn work_that_broke_off_has_failed_only_when_the_keeper_gives_it_up() {
        for status in [Status::Failed, Status::Incomplete] {
            let task = task_with("swap-thursday-dinner", status);
            assert_eq!(event_for_task(&task, false), None);
            let never = |_: &str| false;
            assert!(pending_fires(&house_with(&[&task]), &BTreeSet::new(), never).is_empty());
            let answer = answer_status(&[state_of(&task, false)]).unwrap();
            assert!(answer.contains("get to it shortly"), "{answer}");

            let over = BTreeSet::from([task.id.clone()]);
            assert_eq!(pending_fires(&house_with(&[&task]), &over, never).len(), 1);
            let line = input_for(&task, true, vec![]).unwrap().render();
            assert_eq!(line.as_deref(), Some(FAILED_FINAL_LINE));
            let answer = answer_status(&[state_of(&task, true)]).unwrap();
            assert!(answer.contains("flagged"), "{answer}");
        }
    }

    /// Theo asks Bruno for carbonara. Bruno asks what is missing, and has it put on the list after that.
    fn the_carbonara(question: Status, list: Status) -> WorkGraph {
        let left_by = |from: &str, id: &str, status| {
            let mut task = task_with(id, status);
            task.tags = vec![format!("{}{from}", tasks::FROM)];
            task
        };
        let mut question = left_by("carbonara", "what-is-missing", question);
        question.wait_condition = Some(WaitSpec::All(vec![WaitCondition::HumanInput]));
        let list = left_by("what-is-missing", "onto-the-list", list);
        house_with(&[&task_with("carbonara", Status::Done), &question, &list])
    }

    #[test]
    fn a_request_is_done_when_everything_that_came_out_of_it_is() {
        use LifecycleEvent::{Done, Failed, Started};
        let event = |graph: &WorkGraph, given_up: &[&str]| {
            let given_up = given_up.iter().map(|id| id.to_string()).collect();
            event_for_request(graph.get_task("carbonara").unwrap(), graph, &given_up)
        };
        let (done, waiting) = (Status::Done, Status::Waiting);
        assert_eq!(
            event(&the_carbonara(waiting, Status::Open), &[]),
            Some(Started)
        );
        assert_eq!(
            event(&the_carbonara(done, Status::InProgress), &[]),
            Some(Started)
        );
        assert_eq!(event(&the_carbonara(done, done), &[]), Some(Done));
        assert_eq!(
            event(&the_carbonara(waiting, done), &[]),
            Some(Done),
            "only a question"
        );
        assert_eq!(
            event(&the_carbonara(done, Status::Abandoned), &[]),
            Some(Done)
        );
        let broke_off = the_carbonara(done, Status::Failed);
        assert_eq!(event(&broke_off, &[]), Some(Started), "it gets another try");
        assert_eq!(event(&broke_off, &["onto-the-list"]), Some(Failed));
    }

    #[test]
    fn what_a_helper_leaves_behind_in_a_chat_on_the_website_was_asked_for_there() {
        let sams = TaskOrigin::new(OriginChannel::WebDirect, "sam__otto", "Sam", "otto", None);
        let mut chat = task_with("chat", Status::Done).with_family_origin(&sams);
        chat.tags.push("casa-chat".into());
        let left = |id: &str, by: &str| Task {
            id: id.into(),
            tags: vec![format!("{}{by}", tasks::FROM)],
            ..Default::default()
        };
        let tacos = left("tacos", "chat");
        let mut question = left("which-salsa", "chat");
        question.log = vec![LogEntry {
            timestamp: "2026-12-17T12:00:00Z".into(),
            actor: None,
            user: None,
            message: "Agent parked: awaiting human input".into(),
        }];
        let shopping = left("shopping", "tacos");
        let house = house_with(&[&chat, &tacos, &question, &shopping]);
        let asked_in = |task| tasks::asked_in(&house, task);
        assert_eq!(asked_in(&tacos), Some(sams));
        assert_eq!(asked_in(&chat), None, "they have read the answer");
        assert_eq!(asked_in(&question), None, "that goes to somebody else");
        assert_eq!(asked_in(&shopping), None, "it is part of the tacos");
    }

    #[test]
    fn nothing_takes_back_that_it_is_done() {
        let done = notification_id("carbonara", LifecycleEvent::Done);
        let over = BTreeSet::from(["onto-the-list".to_string()]);
        for list in [Status::InProgress, Status::Failed] {
            let graph = the_carbonara(Status::Done, list);
            assert_eq!(pending_fires(&graph, &over, |_| false).len(), 1);
            assert!(pending_fires(&graph, &over, |id| id == done).is_empty());
        }
    }

    // -- TASK_CREATE tail parsing ---------------------------------------------

    #[test]
    fn lifecycle_extracts_task_create_tail_and_strips_it() {
        let reply = "On it — I'll get the week tweaked.\nTASK_CREATE: tweak this week's meals — carbonara Wed, eggs Tue";
        let d = extract_task_directive(reply);
        assert_eq!(d.reply, "On it — I'll get the week tweaked.");
        assert_eq!(
            d.title.as_deref(),
            Some("tweak this week's meals — carbonara Wed, eggs Tue")
        );
        assert!(!d.reply.contains("TASK_CREATE"));
    }

    #[test]
    fn lifecycle_task_create_is_case_insensitive_and_optional() {
        let d = extract_task_directive("just chatting, no task here");
        assert_eq!(d.title, None);
        assert_eq!(d.reply, "just chatting, no task here");

        let d2 = extract_task_directive("Sure!\ntask_create:   do the thing  ");
        assert_eq!(d2.title.as_deref(), Some("do the thing"));
        assert_eq!(d2.reply, "Sure!");

        // Empty tail → no task, marker still stripped.
        let d3 = extract_task_directive("hi\nTASK_CREATE:");
        assert_eq!(d3.title, None);
        assert_eq!(d3.reply, "hi");
    }

    // -- family-voice rendering -----------------------------------------------

    #[test]
    fn lifecycle_started_names_the_workers() {
        let o = origin();
        let started = |workers: &[String]| {
            render_line(
                &o,
                LifecycleEvent::Started,
                workers,
                None,
                FailureShape::Final,
            )
            .unwrap()
        };
        assert_eq!(
            started(&["nora".into(), "bruno".into()]),
            "Nora and Bruno are on it"
        );
        assert_eq!(started(&["nora".into()]), "Nora is on it");
        // No known workers → the composing persona's own "on it".
        assert_eq!(started(&[]), "Otto's on it");
    }

    /// A frying pan closed every "on it" line, whoever was at work: "Otto's on it 🍳" from
    /// the helper who keeps the calendar. Now it is the sign of the one who is, and none
    /// where the household gave them none.
    #[test]
    fn lifecycle_started_closes_with_the_sign_of_whoever_is_at_work() {
        let at_work = |sign: &str| {
            let mut one = input("t1", LifecycleEvent::Started);
            one.workers = vec!["otto".into()];
            one.signed(sign).render().unwrap()
        };
        assert_eq!(at_work("📅"), "Otto is on it 📅");
        assert_eq!(at_work(""), "Otto is on it");
        assert_eq!(at_work("  "), "Otto is on it");
        // Only that line carries it.
        let mut done = input("t1", LifecycleEvent::Done).signed("📅");
        done.summary = Some("Friday is tacos now".into());
        assert_eq!(done.render().unwrap(), "Done! Friday is tacos now ✅");
    }

    /// THE 7:20 TACO LEAK (morning-taco-bugs). The started-notification composed
    /// "Agent-2972 is on it 🍳" (telegram.log 11:21:48) — a raw worker id spoken
    /// to the family. A worker id must NEVER be a lifecycle name: it is dropped
    /// and the line falls back to the OWNING PERSONA (the origin persona = Bruno
    /// here), producing "Bruno's on it".
    #[test]
    fn lifecycle_started_never_leaks_a_raw_worker_id() {
        let o = TaskOrigin::new(
            OriginChannel::TelegramGroup,
            "-100999",
            "Theo",
            "bruno",
            Some("bruno".to_string()),
        );
        assert_eq!(
            render_line(
                &o,
                LifecycleEvent::Started,
                &["agent-2972".into()],
                None,
                FailureShape::Final
            )
            .unwrap(),
            "Bruno's on it"
        );
        // A safe co-worker still speaks; the junk id is filtered out of the join.
        assert_eq!(
            render_line(
                &o,
                LifecycleEvent::Started,
                &["nora".into(), "agent-2972".into()],
                None,
                FailureShape::Final
            )
            .unwrap(),
            "Nora is on it"
        );
    }

    /// The HARD family-voice gate: across every lifecycle event and a battery of
    /// adversarial worker/origin values (worker ids, task ids, content hashes,
    /// week codes), NO composed line may contain "agent-", a task-id slug, a hash,
    /// or any bare digit. This is the regression guard the composer must satisfy
    /// forever — the family only ever hears a persona's name, never machine jargon.
    #[test]
    fn lifecycle_lines_never_contain_agent_ids_task_ids_or_hashes() {
        let junk = [
            "agent-2972",
            "Agent-2972",
            "task-3",
            "morning-taco-bugs",
            "c10fe2fbdeadbeef",
            "deadbeefcafe",
            "w29",
            "agent_2972",
        ];
        let forbidden = |line: &str| {
            let low = line.to_ascii_lowercase();
            assert!(!low.contains("agent-"), "leaked agent id in {line:?}");
            assert!(!low.contains("agent_"), "leaked agent id in {line:?}");
            assert!(!low.contains("task-"), "leaked task id in {line:?}");
            assert!(
                !low.contains("morning-taco-bugs"),
                "leaked task slug in {line:?}"
            );
            assert!(!low.contains("deadbeef"), "leaked hash in {line:?}");
            assert!(
                !line.chars().any(|c| c.is_ascii_digit()),
                "leaked a raw digit (machine id/hash/week code) in {line:?}"
            );
        };
        for bad in junk {
            for (persona, workers) in [
                (bad, vec![]),
                (bad, vec![bad.to_string()]),
                ("bruno", vec![bad.to_string()]),
            ] {
                let o = TaskOrigin::new(
                    OriginChannel::TelegramGroup,
                    "-100999",
                    "Theo",
                    persona,
                    None,
                );
                // A clean, family-voice summary — the Done "what changed" text is
                // gated elsewhere; here we prove the NAME channel (workers +
                // origin persona) never leaks machine jargon on any event.
                let clean_summary = "the week's updated";
                for event in [
                    LifecycleEvent::Started,
                    LifecycleEvent::Done,
                    LifecycleEvent::Failed,
                ] {
                    // Every not-done shape must clear the gate too — the honest
                    // final/dropped copies are family lines like any other.
                    for shape in [FailureShape::Final, FailureShape::Dropped] {
                        forbidden(
                            &render_line(&o, event, &workers, Some(clean_summary), shape).unwrap(),
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn lifecycle_done_carries_what_changed() {
        let o = origin();
        let summary =
            "Carbonara Wednesday, eggs Tuesday, and fish for Saturday lunch — the week's updated.";
        assert_eq!(
            render_line(
                &o,
                LifecycleEvent::Done,
                &[],
                Some(summary),
                FailureShape::Final
            )
            .unwrap(),
            "Done! Carbonara Wednesday, eggs Tuesday, and fish for Saturday lunch — the week's updated ✅"
        );
        assert_eq!(
            render_line(&o, LifecycleEvent::Done, &[], None, FailureShape::Final).unwrap(),
            "All done — that's sorted ✅"
        );
    }

    #[test]
    fn lifecycle_failed_is_honest_never_technical() {
        // Every family-facing not-done line stays plain and jargon-free.
        for shape in [FailureShape::Final, FailureShape::Dropped] {
            let line = render_line(&origin(), LifecycleEvent::Failed, &[], None, shape).unwrap();
            for jargon in ["panic", "error", "exit", "stderr", "None", "unwrap", "task"] {
                assert!(!line.contains(jargon), "no jargon '{jargon}' in: {line}");
            }
        }
    }

    // -- status questions ------------------------------------------------------

    #[test]
    fn lifecycle_detects_status_questions() {
        for q in [
            "are they done yet?",
            "is it done?",
            "any update on the week?",
            "how's it going with dinner plan",
            "did they finish that",
        ] {
            assert!(is_status_question(q), "should detect: {q}");
        }
        for not in [
            "dinner's done, come eat",
            "thanks!",
            "make carbonara wednesday",
        ] {
            assert!(!is_status_question(not), "should NOT detect: {not}");
        }
    }

    #[test]
    fn lifecycle_answers_status_from_live_state() {
        // Nothing stamped → no answer, fall back to a normal chat turn.
        assert_eq!(answer_status(&[]), None);

        let running = TaskState {
            what: "tweak this week's meals".into(),
            event: Some(LifecycleEvent::Started),
            summary: None,
            shape: None,
        };
        let a = answer_status(&[running]).unwrap();
        assert!(a.contains("on it now"), "{a}");
        assert!(a.contains("tweak this week's meals"), "{a}");

        let done = TaskState {
            what: "tweak this week's meals".into(),
            event: Some(LifecycleEvent::Done),
            summary: Some("carbonara Wednesday, eggs Tuesday".into()),
            shape: None,
        };
        let a2 = answer_status(&[done]).unwrap();
        assert!(a2.starts_with("All done"), "{a2}");
        assert!(a2.contains("carbonara Wednesday"), "{a2}");
    }

    // -- follow requests -------------------------------------------------------

    #[test]
    fn lifecycle_detects_follow_requests() {
        assert!(is_follow_request("let me know when they are done"));
        assert!(is_follow_request("ping me when it's ready"));
        assert!(is_follow_request("keep me posted"));
        assert!(!is_follow_request("make the change please"));
    }

    // -- summary extraction from a task ---------------------------------------

    #[test]
    fn lifecycle_summary_reads_the_worker_log_line() {
        let log_line = |msg: &str| LogEntry {
            timestamp: "2026-07-13T12:00:00".into(),
            actor: None,
            user: None,
            message: msg.into(),
        };
        let mut t = task_with("x", Status::Done);
        t.log.push(log_line("Starting implementation"));
        t.log.push(log_line(
            "LIFECYCLE_SUMMARY: carbonara Wednesday, eggs Tuesday, fish Saturday lunch",
        ));
        assert_eq!(
            summary_for_task(&t).as_deref(),
            Some("carbonara Wednesday, eggs Tuesday, fish Saturday lunch")
        );
        let mut plain = task_with("y", Status::Done);
        plain.log.push(log_line("did stuff"));
        assert_eq!(summary_for_task(&plain), None);
    }

    // -- the tick: exactly-once + pacing cap ----------------------------------

    fn input(task_id: &str, event: LifecycleEvent) -> LifecycleInput {
        LifecycleInput {
            task_id: task_id.to_string(),
            origin: origin(),
            event,
            workers: vec!["nora".into(), "bruno".into()],
            summary: None,
            failure: FailureShape::Final,
            sign: String::new(),
        }
    }

    #[test]
    fn lifecycle_tick_fires_each_event_exactly_once() {
        let mut log = FiredLog::default();
        let mut store = DigestStore::default();
        let policy = DigestPolicy::default();

        let inputs = vec![input("t1", LifecycleEvent::Started)];
        let r1 = lifecycle_tick(&inputs, &mut log, &mut store, now(), &policy);
        assert_eq!(r1.fired.len(), 1);
        assert_eq!(r1.fired[0].text, "Nora and Bruno are on it");

        // Same event again → already fired, nothing new.
        let r2 = lifecycle_tick(&inputs, &mut log, &mut store, now(), &policy);
        assert!(r2.fired.is_empty(), "must not re-fire a sent notification");

        // The Done event for the SAME task is a distinct id → fires once.
        let done = vec![input("t1", LifecycleEvent::Done)];
        let r3 = lifecycle_tick(&done, &mut log, &mut store, now(), &policy);
        assert_eq!(r3.fired.len(), 1);
    }

    #[test]
    fn lifecycle_tick_bypasses_the_pacing_cap() {
        let mut log = FiredLog::default();
        let mut store = DigestStore::default();
        let policy = DigestPolicy::default(); // standalone_cap = 3

        // Four distinct report-backs to the same person at once. A report-back is
        // a REPLY to an ask the human made, not a proactive ping, so it is exempt
        // from the daily standalone cap — all four fire standalone, none folds
        // into the digest. (This is the live regression: the pesto "done" reply
        // was swallowed once earlier asks had spent the cap of 3.)
        let inputs = vec![
            input("a", LifecycleEvent::Done),
            input("b", LifecycleEvent::Done),
            input("c", LifecycleEvent::Done),
            input("d", LifecycleEvent::Done),
        ];
        let r = lifecycle_tick(&inputs, &mut log, &mut store, now(), &policy);
        assert_eq!(
            r.fired.len(),
            4,
            "every report-back reaches the human standalone"
        );
        assert!(
            r.capped.is_empty(),
            "a reply is never folded into the digest"
        );
        // All four are recorded so a re-tick fires none of them again.
        let r2 = lifecycle_tick(&inputs, &mut log, &mut store, now(), &policy);
        assert!(r2.fired.is_empty() && r2.capped.is_empty());
    }

    #[test]
    fn lifecycle_tick_skips_unaddressed_origins() {
        let mut log = FiredLog::default();
        let mut store = DigestStore::default();
        let policy = DigestPolicy::default();
        let mut inp = input("t", LifecycleEvent::Started);
        inp.origin.requester = String::new(); // nobody to reach
        let r = lifecycle_tick(&[inp], &mut log, &mut store, now(), &policy);
        assert!(r.fired.is_empty() && r.capped.is_empty());
    }

    #[test]
    fn lifecycle_input_from_task_needs_origin_and_an_event() {
        let stamped_running = task_with("t", Status::InProgress);
        assert!(input_for(&stamped_running, false, vec![]).is_some());

        let mut unstamped = task_with("t", Status::InProgress);
        unstamped.tags.clear();
        assert!(input_for(&unstamped, false, vec![]).is_none());

        let stamped_open = task_with("t", Status::Open); // no event yet
        assert!(input_for(&stamped_open, false, vec![]).is_none());
    }

    #[test]
    fn lifecycle_derive_task_id_slugs_and_dedupes() {
        // Slug of the first words, dashed and lowercased.
        assert_eq!(
            derive_task_id("Tweak this week's meals — carbonara Wed", |_| false),
            "tweak-this-week-s-meals"
        );
        // Empty/punctuation-only title falls back to a stable base.
        assert_eq!(derive_task_id("!!!", |_| false), "chat-task");
        // Collisions get a numeric suffix until free.
        let taken = |id: &str| id == "make-dinner" || id == "make-dinner-2";
        assert_eq!(derive_task_id("Make dinner", taken), "make-dinner-3");
    }

    // -- payoff content: title fallback + strict length cap ------------------

    #[test]
    fn lifecycle_done_falls_back_to_the_title_when_no_summary_recorded() {
        // A Done task with no LIFECYCLE_SUMMARY log line must NOT ship the bare
        // generic — it echoes what changed from the title (the first-live-test gap).
        let mut t = task_with("replace-friday-dinner-chicken-with-trout", Status::Done);
        t.title = "replace friday dinner chicken with trout".into();
        let input = input_for(&t, false, vec![]).unwrap();
        let line = input.render().unwrap();
        assert!(line.starts_with("Done!"), "{line}");
        assert!(line.contains("trout"), "must say what changed: {line}");
        assert_ne!(line, "All done — that's sorted ✅");
    }

    #[test]
    fn lifecycle_done_never_reads_a_dev_ticket_title_back_to_the_family() {
        // THE LIVE LEAK (2026-08-19, Telegram). The family said "I have to pick up the
        // kids, can you tell this to the developer"; a task was filed under an
        // engineering title; and the Done ping spoke it to them word for word.
        let leaked = "Report Casa calendar sync issue — user has standing kids pickup obligation \
             not reflected in system";
        assert!(
            reads_like_a_dev_ticket(leaked),
            "the exact leaked title must be caught"
        );
        let mut t = task_with("report-casa-calendar-sync-issue", Status::Done);
        t.title = leaked.into();
        let line = input_for(&t, false, vec![]).unwrap().render().unwrap();
        // Degrades to the warm generic — the family still hears that it is done.
        assert_eq!(line, "All done — that's sorted ✅");
        for machine in ["user", "system", "sync issue", "Report Casa"] {
            assert!(
                !line.contains(machine),
                "engineering prose reached the family: {line}"
            );
        }
    }

    #[test]
    fn the_dev_ticket_gate_still_lets_ordinary_family_titles_through() {
        // The gate's whole cost is a lost specific echo, so it must not eat the echoes
        // that made it worth having. These are the shapes the family actually asks for.
        for title in [
            "replace friday dinner chicken with trout",
            "add Thursday dinner: grilled tofu",
            "put milk and eggs on the shopping list",
            "move Mira's swimming to Saturday morning",
            "book the dentist for Bruno",
            "remind me to pay the school trip",
        ] {
            assert!(
                !reads_like_a_dev_ticket(title),
                "family title wrongly gated: {title}"
            );
            assert!(
                fallback_summary_from_title(title).is_some(),
                "family title lost its echo: {title}"
            );
        }
        // …and the ops-jargon gate is wired in on this path too, not just the new list.
        assert_eq!(fallback_summary_from_title("restart the dispatcher"), None);
        assert_eq!(
            fallback_summary_from_title("Remind Kim on Friday to call the vet").unwrap(),
            "I'll remind Kim on Friday to call the vet"
        );
    }

    /// A task the house made itself is titled for the helpers ("Follow up on chat request:
    /// …"). The family heard that title read back: "Done! Follow up on chat request: add …".
    #[test]
    fn done_says_what_was_asked_for_and_not_the_title_of_a_task_the_house_made_itself() {
        use crate::notify::parity::fallback_task_title;
        let title = fallback_task_title("add a green salad to Monday dinner", "Sure, on it!");
        let mut made = task_with("follow-up-on-chat-request", Status::Done);
        made.title = title.clone();
        assert_eq!(
            summary_with_fallback(&made, LifecycleEvent::Done).as_deref(),
            Some("Add a green salad to Monday dinner")
        );
        let done = render_line(
            &origin(),
            LifecycleEvent::Done,
            &[],
            fallback_summary_from_title(&title).as_deref(),
            FailureShape::Final,
        );
        assert_eq!(done.unwrap(), "Done! Add a green salad to Monday dinner ✅");
        // With nothing asked in words there is nothing to say back.
        assert_eq!(
            fallback_summary_from_title(&fallback_task_title("  ", "")),
            None
        );
    }

    #[test]
    fn lifecycle_recorded_summary_beats_the_title_fallback() {
        let mut t = task_with("replace-friday-dinner", Status::Done);
        t.title = "replace friday dinner chicken with trout".into();
        t.log.push(LogEntry {
            timestamp: "2026-07-13T12:00:00".into(),
            actor: None,
            user: None,
            message: "LIFECYCLE_SUMMARY: Friday's dinner is now roast trout & potatoes".into(),
        });
        let line = input_for(&t, false, vec![]).unwrap().render().unwrap();
        assert_eq!(
            line,
            "Done! Friday's dinner is now roast trout & potatoes ✅"
        );
    }

    #[test]
    fn lifecycle_started_and_failed_never_quote_the_title() {
        // The fallback is Done-only: a Started/Failed line stays voice-generic.
        let running = task_with("swap-the-meals", Status::InProgress);
        assert_eq!(input_for(&running, false, vec![]).unwrap().summary, None);
        let failed = task_with("swap-the-meals", Status::Failed);
        let line = input_for(&failed, true, vec![]).unwrap().render().unwrap();
        assert!(
            !line.contains("swap"),
            "failed line must not quote the title: {line}"
        );
    }

    #[test]
    fn lifecycle_summary_is_capped_to_a_one_liner() {
        let long = "a ".repeat(200); // ~400 chars, well over the cap
        let line = render_line(
            &origin(),
            LifecycleEvent::Done,
            &[],
            Some(&long),
            FailureShape::Final,
        )
        .unwrap();
        // "Done! " + capped body + " ✅" — body must respect SUMMARY_MAX_CHARS.
        assert!(line.ends_with('✅'));
        assert!(line.contains('…'), "over-long summary is elided: {line}");
        let body = line.trim_start_matches("Done! ").trim_end_matches(" ✅");
        assert!(
            body.chars().count() <= SUMMARY_MAX_CHARS,
            "capped body is {} chars: {body}",
            body.chars().count()
        );
    }

    // -- the coordinator's transition trigger gate ----------------------------

    #[test]
    fn lifecycle_pending_fires_only_for_unreported_origin_transitions() {
        let never = |_: &str| false;
        let over = BTreeSet::new();

        // Origin-stamped + running + not-yet-fired → one pending fire.
        let running = task_with("t1", Status::InProgress);
        let p = pending_fires(&house_with(&[&running]), &over, never);
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].event, LifecycleEvent::Started);
        assert_eq!(
            p[0].notification_id,
            notification_id("t1", LifecycleEvent::Started)
        );

        // Already fired → silence (dedupe on retries).
        let fired_id = p[0].notification_id.clone();
        let already = |id: &str| id == fired_id;
        assert!(pending_fires(&house_with(&[&running]), &over, already).is_empty());

        // Non-origin task → silence.
        let mut unstamped = task_with("t2", Status::InProgress);
        unstamped.tags.clear();
        assert!(pending_fires(&house_with(&[&unstamped]), &over, never).is_empty());

        // Origin but nobody to reach → silence (can't spin the trigger).
        let mut unaddressed = task_with("t3", Status::Done);
        let nobody = TaskOrigin {
            requester: String::new(),
            ..origin()
        };
        unaddressed.set_family_origin(&nobody);
        assert!(pending_fires(&house_with(&[&unaddressed]), &over, never).is_empty());

        // Still queued (Open) → owes nothing yet.
        let open = task_with("t4", Status::Open);
        assert!(pending_fires(&house_with(&[&open]), &over, never).is_empty());
    }

    #[test]
    fn lifecycle_pending_fires_tracks_the_event_as_status_advances() {
        let never = |_: &str| false;
        // The SAME task at Done is a distinct pending fire from its Started one.
        let done = task_with("t1", Status::Done);
        let p = pending_fires(&house_with(&[&done]), &BTreeSet::new(), never);
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].event, LifecycleEvent::Done);
    }

    // -- THE PIZZA REGRESSION: honest not-done voice -------------------------
    //
    // 2026-07-24, Theo's group: three rapid messages minted three tasks
    // (14:27/28/29). Dedupe correctly abandoned two as duplicates of the
    // survivor — and each abandon spoke "Ran into a snag on that one — I'll take
    // another crack at it. Sorry for the wait!" to the family, twice, from two
    // personas. Nothing had failed (the survivor landed the pizza) and no
    // machinery was going to retry anything.

    /// The exact live reason strings, verbatim from `.wg/graph.jsonl`.
    fn duplicate_reason() -> String {
        "Duplicate of update-saturday-dinner-plan-to — the Telegram listener created three \
         tasks (14:27/14:28/14:29) from Theo's single 'pizza tomorrow night' request. \
         Consolidated into one owner to avoid concurrent edits to the same live plan file."
            .to_string()
    }

    fn abandoned_duplicate(id: &str) -> Task {
        let mut t = task_with(id, Status::Abandoned);
        t.failure_reason = Some(duplicate_reason());
        t
    }

    #[test]
    fn duplicate_abandon_is_completely_silent() {
        let dup = abandoned_duplicate("prep-margherita-pizza-for-saturday");

        // (a) The event itself is suppressed, so every consumer is silent at once.
        assert!(is_silent_duplicate(&dup));
        assert_eq!(failure_shape(&dup), FailureShape::Duplicate);
        assert_eq!(
            event_for_task(&dup, false),
            None,
            "a duplicate-abandon owes the family NO lifecycle event"
        );

        // (b) The coordinator's trigger never spins for it.
        assert!(
            pending_fires(&house_with(&[&dup]), &BTreeSet::new(), |_| false).is_empty(),
            "a duplicate-abandon must not be a pending fire"
        );

        // (c) No input is built, so nothing can be rendered or sent.
        assert!(input_for(&dup, false, vec!["bruno".into()]).is_none());

        // (d) Even if a Duplicate shape reaches the renderer, it renders nothing.
        assert_eq!(
            render_line(
                &origin(),
                LifecycleEvent::Failed,
                &[],
                None,
                FailureShape::Duplicate
            ),
            None
        );

        // (e) And the tick fires nothing — not even a capped/recorded entry.
        let mut log = FiredLog::default();
        let mut store = DigestStore::default();
        let policy = DigestPolicy::default();
        let mut inp = input("prep-margherita-pizza-for-saturday", LifecycleEvent::Failed);
        inp.failure = FailureShape::Duplicate;
        let r = lifecycle_tick(&[inp], &mut log, &mut store, now(), &policy);
        assert!(r.fired.is_empty(), "no family line for a duplicate-abandon");
        assert!(r.capped.is_empty());
    }

    #[test]
    fn duplicate_abandon_via_superseded_by_is_silent_too() {
        // `wg abandon --superseded-by <survivor>` records the same fact
        // structurally, with no prose reason at all.
        let mut dup = task_with("change-saturday-dinner-from-pasta", Status::Abandoned);
        dup.superseded_by = vec!["update-saturday-dinner-plan-to".to_string()];
        assert!(is_silent_duplicate(&dup));
        assert_eq!(event_for_task(&dup, false), None);
    }

    #[test]
    fn non_duplicate_abandon_is_honest() {
        // Genuinely dropped work still owes the family a word.
        let mut dropped = task_with("book-the-dentist", Status::Abandoned);
        dropped.failure_reason = Some("no longer needed for this week".into());
        assert!(!is_silent_duplicate(&dropped));
        assert_eq!(failure_shape(&dropped), FailureShape::Dropped);
        assert_eq!(
            event_for_task(&dropped, false),
            Some(LifecycleEvent::Failed),
            "a real drop is still reported"
        );

        let line = input_for(&dropped, false, vec![]).unwrap().render();
        assert_eq!(line.as_deref(), Some(ABANDON_DROPPED_LINE));
    }

    #[test]
    fn status_answer_skips_duplicates() {
        // A consolidated duplicate is invisible to "are they done yet?" — the
        // survivor's own state answers the question.
        let dup = state_of(&abandoned_duplicate("prep-margherita-pizza"), false);
        assert_eq!(dup.shape, Some(FailureShape::Duplicate));
        assert_eq!(
            answer_status(&[dup.clone()]),
            None,
            "a duplicate alone is nothing to report"
        );

        let done = TaskState {
            what: "make Saturday dinner pizza".into(),
            event: Some(LifecycleEvent::Done),
            summary: Some("Saturday is pizza margherita".into()),
            shape: None,
        };
        let a = answer_status(&[dup, done]).unwrap();
        assert!(a.starts_with("All done"), "{a}");
        assert!(!a.contains("queued"), "a duplicate is not 'queued up': {a}");
    }

    #[test]
    fn lifecycle_dry_run_line_shows_where_and_as_whom() {
        let fire = LifecycleFire {
            task_id: "tweak-w29-meals".into(),
            event: LifecycleEvent::Started,
            origin: origin(),
            text: "Nora and Bruno are on it".into(),
        };
        let line = dry_run_line(&fire);
        assert!(line.contains("chat 12345"));
        assert!(line.contains("bot 'otto'"));
        assert!(line.contains("Nora and Bruno are on it"));
    }
}
