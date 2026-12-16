//! Meal feedback — the loop that makes the agents *persistent*.
//!
//! This closes the circle from a **planned dinner** to the **next week's plan**:
//!
//! 1. **The ask.** The evening after a cooked dinner, Bruno sends the family one
//!    warm line — *"How was the salmon? 👍👎 or just tell me."* — via
//!    [`compose_ask`]. It is rate-limited so it never nags (see [`AskGate`]).
//! 2. **The routing.** A reaction or reply routes back to Bruno through the
//!    existing election (name / reply → Bruno). [`parse_rating_reply`] turns that
//!    free-text/emoji reply into a structured [`Verdict`] + note — the "intent
//!    routing" step.
//! 3. **The memory.** Ratings persist as append-only JSONL at
//!    `<root>/plans/feedback.jsonl` ([`feedback_path_for`] / [`append_rating`] /
//!    [`load_ratings`]) *and* get summarised into a warm one-liner for Bruno's and
//!    Nora's session summaries ([`render_session_note`]) so their conversational
//!    selves know it ("you all loved the stir-fry; beets are banned").
//! 4. **The loop.** The Sunday plan draft consumes the ratings: [`render_plan_briefing`]
//!    renders the winners-to-repeat / losers-to-drop block that the
//!    `weekly-plan-sunday` prompt reads, so next week's dinners actually reflect
//!    what the family liked ("beef stir-fry is back by popular demand").
//!
//! Everything here is pure or filesystem-append-only and needs no live Telegram
//! socket, so the whole loop is unit-testable from seeded fixtures. The dish name
//! for "the ask" comes from [`crate::notify::family_plan`] (`meal_on(today)`), so
//! this module never has to re-parse the plan markdown itself.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

/// How the family felt about a dinner, strongest-positive to strongest-negative.
///
/// A [`Verdict`] carries a numeric [`Verdict::score`] so many ratings for one
/// dish aggregate into a single winner/loser signal (see [`summarize`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Enthusiastic — "loved it", "amazing", "best yet", 😋.
    Loved,
    /// Positive — "yes", "good", "nice", 👍.
    Liked,
    /// Indifferent — "meh", "it was fine", "ok".
    Meh,
    /// Negative — "no", "not again", "too bland", 👎.
    Disliked,
}

impl Verdict {
    /// Aggregation weight. Positive = keep it, negative = drop it. `Meh` is a
    /// neutral zero so a lone shrug neither promotes nor retires a dish.
    pub fn score(self) -> i64 {
        match self {
            Verdict::Loved => 2,
            Verdict::Liked => 1,
            Verdict::Meh => 0,
            Verdict::Disliked => -2,
        }
    }

    /// Stable wire token for JSONL persistence.
    pub fn as_str(self) -> &'static str {
        match self {
            Verdict::Loved => "loved",
            Verdict::Liked => "liked",
            Verdict::Meh => "meh",
            Verdict::Disliked => "disliked",
        }
    }

    /// Parse a persisted token back into a [`Verdict`]; `None` for anything else.
    pub fn from_str(s: &str) -> Option<Verdict> {
        match s.trim().to_ascii_lowercase().as_str() {
            "loved" => Some(Verdict::Loved),
            "liked" => Some(Verdict::Liked),
            "meh" => Some(Verdict::Meh),
            "disliked" => Some(Verdict::Disliked),
            _ => None,
        }
    }

    /// The thumb/emoji face for this verdict, for a briefing bullet.
    pub fn emoji(self) -> &'static str {
        match self {
            Verdict::Loved => "😋",
            Verdict::Liked => "👍",
            Verdict::Meh => "😐",
            Verdict::Disliked => "👎",
        }
    }
}

/// One recorded reaction to a dinner — the durable unit of family memory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MealRating {
    /// Epoch milliseconds when the rating was recorded.
    pub ts: i64,
    /// The dish that was rated, e.g. `"Beef stir-fry"`. Compared case-folded
    /// and whitespace-collapsed when aggregating (see [`dish_key`]).
    pub dish: String,
    /// Who reacted — the human's display handle (never a numeric user id).
    pub rater: String,
    /// The structured sentiment.
    pub verdict: Verdict,
    /// The free-text note the human added, if any ("too much salt"). Empty when
    /// the reaction was a bare thumb.
    pub note: String,
}

impl MealRating {
    /// Serialize to ONE compact JSON line (no trailing newline). Built from an
    /// explicit object literal so the emitted keys stay pinned regardless of any
    /// future field added to the struct.
    pub fn to_json_line(&self) -> String {
        serde_json::json!({
            "ts": self.ts,
            "dish": self.dish,
            "rater": self.rater,
            "verdict": self.verdict.as_str(),
            "note": self.note,
        })
        .to_string()
    }

    /// Parse one JSONL line back into a [`MealRating`]; `None` on any malformed
    /// line so a half-written file still yields whatever rows are valid.
    pub fn from_json_line(line: &str) -> Option<MealRating> {
        let v: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
        Some(MealRating {
            ts: v.get("ts").and_then(|x| x.as_i64()).unwrap_or(0),
            dish: v.get("dish")?.as_str()?.to_string(),
            rater: v
                .get("rater")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            verdict: Verdict::from_str(v.get("verdict").and_then(|x| x.as_str())?)?,
            note: v
                .get("note")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
        })
    }
}

// ---------------------------------------------------------------------------
// The ask (family voice)
// ---------------------------------------------------------------------------

/// Compose a warm one-line ask for a just-cooked dish. Family voice
/// (docs/04): natural, one clear ask, no jargon, offers the low-effort 👍👎 path
/// *and* an open door for a sentence. The delivering bot already presents the
/// configured voice, so the text carries no compiled persona signature. `dish`
/// is tonight's dinner from the plan.
pub fn compose_ask(dish: &str) -> String {
    let dish = dish.trim();
    if dish.is_empty() {
        return "How was dinner tonight? 👍 👎 or just tell me — I'll keep notes for next week."
            .to_string();
    }
    // Lower-case the leading article-free dish so it reads like speech in the
    // sentence ("How was the salmon?"), but keep it verbatim if it looks like a
    // proper name (starts with an already-capitalised multi-word dish is fine as-is).
    format!(
        "How was the {dish} tonight? 👍 👎 or just tell me — I'll remember it for next week.",
        dish = speakable_dish(dish)
    )
}

static NOBODY_COOKS: LazyLock<Regex> = LazyLock::new(|| {
    let ways = [
        r"\b(?:dining|eating|eat|going|go|night|dinner)\s+out\b|\brestaurant\b",
        r"\bout\s+for\s+(?:dinner|supper|food)\b",
        r"\btake[\s-]?(?:away|out)\b|\border(?:ing)?\s+(?:in|out|food|pizza)\b|\bdelivery\b",
        r"\bnot?\s+cook(?:ing)?\b|\bnight\s+off\b",
        // Somebody is out. Not "chicken is out of the freezer".
        r"(?:\b(?:is|are)|['’](?:s|re))\s+out\s*(?:$|[—–\-,.;:!?)]|\b(?:this|tonight|all|late|until|till|for|at)\b)",
        r"^\W*(?:out|away)\b",
    ];
    Regex::new(&format!("(?i){}", ways.join("|"))).expect("a valid expression")
});

/// Whether the plan says that nobody cooks that evening. The week page has the same rule in
/// `isNonCookDish`, where leftovers count too; here they do not, because somebody ate them.
pub fn nobody_cooks(dish: &str) -> bool {
    NOBODY_COOKS.is_match(dish)
}

/// Fold a plan dish name into something that reads inside a sentence: trim, and
/// lower-case a leading capital *unless* the whole thing is already multi-word
/// Title Case that would look odd lowered. Keeps it simple and warm.
fn speakable_dish(dish: &str) -> String {
    let dish = dish.trim();
    // Keep the ask crisp and speakable: drop a trailing parenthetical like
    // "(leftovers)" and any comma-separated sides, so a plan slot like
    // "Baked salmon, roasted potatoes, green beans" reads as "the baked salmon".
    let base = dish
        .split(" (")
        .next()
        .unwrap_or(dish)
        .split(',')
        .next()
        .unwrap_or(dish)
        .trim();
    let mut chars = base.chars();
    match chars.next() {
        Some(first) => first.to_ascii_lowercase().to_string() + chars.as_str(),
        None => String::new(),
    }
}

// ---------------------------------------------------------------------------
// Intent routing: reply / reaction -> Verdict
// ---------------------------------------------------------------------------

/// Turn a human's reply (or bare emoji reaction) to the ask into a structured
/// rating. Returns the [`Verdict`] plus a cleaned note (the original text with
/// leading/trailing whitespace trimmed and pure-emoji-only replies reduced to an
/// empty note). `None` when the reply carries no legible sentiment at all — the
/// caller can then leave it unrecorded rather than invent a rating.
///
/// Precedence: an explicit 👍/👎 (or its word) wins over a merely "meh"; a
/// strong love word promotes 👍 to [`Verdict::Loved`]. This is the "intent
/// routing" seam — the election has already decided the reply belongs to Bruno;
/// this decides *what the reply means*.
pub fn parse_rating_reply(text: &str) -> Option<(Verdict, String)> {
    let raw = text.trim();
    if raw.is_empty() {
        return None;
    }
    // Emoji signals.
    let has_up = raw.contains('\u{1F44D}'); // 👍
    let has_down = raw.contains('\u{1F44E}'); // 👎
    let has_love = raw.contains('\u{2764}') // ❤
        || raw.contains('\u{1F60B}') // 😋
        || raw.contains('\u{1F929}') // 🤩
        || raw.contains('\u{1F60D}'); // 😍
    let has_yuck = raw.contains('\u{1F922}') // 🤢
        || raw.contains('\u{1F92E}'); // 🤮

    // Word signals (checked on a lowercased copy). Kept small and legible; this
    // is family chat, not sentiment analysis.
    let loved_words = [
        "loved",
        "love it",
        "amazing",
        "delicious",
        "incredible",
        "best",
        "so good",
        "fantastic",
        "yum",
        "yummy",
        "perfect",
        "obsessed",
        "10/10",
    ];
    let liked_words = [
        "liked",
        "good",
        "nice",
        "tasty",
        "great",
        "yes",
        "yep",
        "thumbs up",
        "solid",
        "enjoyed",
        "please again",
        "again please",
        "more of this",
    ];
    let meh_words = [
        "meh", "ok", "okay", "fine", "average", "alright", "so-so", "so so", "not bad",
    ];
    let disliked_words = [
        "no thanks",
        "not again",
        "hated",
        "gross",
        "bland",
        "too salty",
        "yuck",
        "awful",
        "bad",
        "disgusting",
        "won't miss",
        "wont miss",
        "skip",
        "not for me",
        "dry",
        "overcooked",
        "banned",
    ];

    // WORD BOUNDARIES, NOT BARE SUBSTRINGS (2026-10-07). This was
    // `set.iter().any(|w| lower.contains(w))`, and the first fully unattended capture of the
    // record half recorded a FALSE rating from it: the family asked "How to cook it?" and the
    // meh list's "ok" matched inside "c-ok" — `verdict:"meh"` written to the family's durable
    // memory, the ask flipped answered, no operator involved. Same trap family: "laundry day"
    // and "badminton" both record a DISLIKE, which is the verdict that retires a dish.
    //
    // Reuses `parity::contains_phrase` rather than a second matcher: it already handles the
    // multi-word entries these lists carry ("not bad", "so so", "love it"), and the repo has
    // paid for one vocabulary-matching bug already (the shopping "can" misroute).
    let hay = crate::notify::parity::normalize(raw);
    let word_hit = |set: &[&str]| {
        set.iter()
            .any(|w| crate::notify::parity::contains_phrase(&hay, w))
    };

    // A LONGER PHRASE CONSUMES THE SHORTER ONE IT CONTAINS. Boundaries alone do not save
    // "not bad at all": "not bad" (meh) and "bad" (disliked) BOTH match at proper boundaries,
    // and the precedence below resolves disliked first — so a compliment is recorded as a
    // dislike. Blanking the matched meh phrases before the disliked sweep is what makes
    // "not bad at all" meh while leaving "not bad, but the fish was bad" disliked, because
    // only the overlapping occurrence is consumed.
    let mut masked = hay.clone();
    for w in meh_words.iter() {
        if crate::notify::parity::contains_phrase(&masked, w) {
            masked = masked.replace(w, &" ".repeat(w.len()));
        }
    }
    let disliked_hit = disliked_words
        .iter()
        .any(|w| crate::notify::parity::contains_phrase(&masked, w));

    let loved = has_love || word_hit(&loved_words);
    let disliked = has_down || has_yuck || disliked_hit;
    let liked = has_up || word_hit(&liked_words);
    let meh = word_hit(&meh_words);

    // Resolve precedence. Strong signals first; a plain "no" is a dislike even if
    // the message also thanks the cook.
    let verdict = if loved && !disliked {
        Some(Verdict::Loved)
    } else if disliked && !loved {
        Some(Verdict::Disliked)
    } else if liked && !disliked {
        Some(Verdict::Liked)
    } else if meh {
        Some(Verdict::Meh)
    } else if loved && disliked {
        // Genuinely mixed ("loved the sauce, hated the beets") — call it Meh and
        // keep the note, which carries the nuance a human can read.
        Some(Verdict::Meh)
    } else {
        None
    }?;

    Some((verdict, cleaned_note(raw)))
}

/// Reduce a reply to the note we persist: trim, collapse internal newlines to
/// spaces, and drop it entirely if what remains is only emoji/punctuation (a bare
/// 👍 has no note worth keeping). Length-capped so a pathological paste can't
/// bloat the memory file.
fn cleaned_note(raw: &str) -> String {
    const MAX_NOTE: usize = 400;
    let joined = raw
        .split('\n')
        .map(|p| p.trim())
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    // If it's only symbols/emoji/whitespace, there's no textual note.
    let has_letters = joined.chars().any(|c| c.is_alphanumeric());
    if !has_letters {
        return String::new();
    }
    if joined.chars().count() > MAX_NOTE {
        joined.chars().take(MAX_NOTE).collect()
    } else {
        joined
    }
}

// ---------------------------------------------------------------------------
// Persistence: plans/feedback.jsonl
// ---------------------------------------------------------------------------

/// The ratings file for a project root: `<root>/plans/feedback.jsonl`. Lives
/// under `plans/` beside the weekly plan markdown so the Sunday drafter finds the
/// family's memory right next to the document it is about to rewrite.
pub fn feedback_path_for(project_root: &Path) -> PathBuf {
    project_root.join("plans").join("feedback.jsonl")
}

/// Append one rating, creating `plans/` on first write. Append-only: one compact
/// JSON object per line plus a trailing newline.
pub fn append_rating(path: &Path, rating: &MealRating) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    file.write_all(rating.to_json_line().as_bytes())?;
    file.write_all(b"\n")?;
    Ok(())
}

/// Load every valid rating from the file, skipping malformed/blank lines. Missing
/// file yields an empty vec (no ratings yet is not an error).
pub fn load_ratings(path: &Path) -> Vec<MealRating> {
    let content = match fs::read_to_string(path) {
        Ok(c) => c,
        Err(_) => return Vec::new(),
    };
    content
        .lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(MealRating::from_json_line)
        .collect()
}

// ---------------------------------------------------------------------------
// Rate limiting: the nag gate
// ---------------------------------------------------------------------------

/// A record of one ask Bruno sent, and whether the family answered it. Persisted
/// append-only at `<root>/plans/feedback-asks.jsonl` so the gate survives a
/// restart of the listener.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AskRecord {
    /// Epoch milliseconds when the ask was sent.
    pub ts: i64,
    /// The dish the ask was about.
    pub dish: String,
    /// Whether at least one family member replied to this ask.
    pub responded: bool,
}

impl AskRecord {
    pub fn to_json_line(&self) -> String {
        serde_json::json!({
            "ts": self.ts,
            "dish": self.dish,
            "responded": self.responded,
        })
        .to_string()
    }

    pub fn from_json_line(line: &str) -> Option<AskRecord> {
        let v: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
        Some(AskRecord {
            ts: v.get("ts").and_then(|x| x.as_i64()).unwrap_or(0),
            dish: v.get("dish")?.as_str()?.to_string(),
            responded: v
                .get("responded")
                .and_then(|x| x.as_bool())
                .unwrap_or(false),
        })
    }
}

/// Why a proposed ask was allowed or suppressed. [`AskDecision::reason`] is a
/// short human-readable string for the log — never sent to the family.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AskDecision {
    /// Go ahead and send the ask.
    Send,
    /// Suppress the ask; the string says why (for the operator log).
    Skip(String),
}

impl AskDecision {
    pub fn should_send(&self) -> bool {
        matches!(self, AskDecision::Send)
    }
    pub fn reason(&self) -> &str {
        match self {
            AskDecision::Send => "ok",
            AskDecision::Skip(r) => r,
        }
    }
}

/// The path for the ask log: `<root>/plans/feedback-asks.jsonl`.
pub fn ask_log_path_for(project_root: &Path) -> PathBuf {
    project_root.join("plans").join("feedback-asks.jsonl")
}

/// Append one ask record.
pub fn append_ask(path: &Path, ask: &AskRecord) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    file.write_all(ask.to_json_line().as_bytes())?;
    file.write_all(b"\n")?;
    Ok(())
}

/// Load every ask record from the log (oldest first, file order).
pub fn load_asks(path: &Path) -> Vec<AskRecord> {
    let content = match fs::read_to_string(path) {
        Ok(c) => c,
        Err(_) => return Vec::new(),
    };
    content
        .lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(AskRecord::from_json_line)
        .collect()
}

/// The nag gate — decides whether Bruno may send tonight's ask.
///
/// Two rules, both from the task's "don't nag" requirement:
///
/// * **Max one ask per day.** If any prior ask landed on the same UTC calendar
///   day as `now_ms`, skip — one gentle question per evening, never a barrage.
/// * **Stop after silence.** If the two most recent asks both went unanswered
///   (`responded == false`), skip — the family has signalled they don't want to
///   rate right now, so we back off until they engage again (any future recorded
///   rating flips the latest ask to answered and reopens the gate).
///
/// Pure: takes the loaded ask history and the current time, returns a decision.
pub fn gate(asks: &[AskRecord], now_ms: i64, tz_offset_ms: i64) -> AskDecision {
    // Rule 1: one per LOCAL civil day (see day_bucket).
    let today = day_bucket(now_ms, tz_offset_ms);
    if asks.iter().any(|a| day_bucket(a.ts, tz_offset_ms) == today) {
        return AskDecision::Skip("already asked today".to_string());
    }

    // Rule 2: don't nag after two silent asks in a row. Look at the two most
    // recent asks by timestamp.
    let mut recent: Vec<&AskRecord> = asks.iter().collect();
    recent.sort_by_key(|a| a.ts);
    let n = recent.len();
    if n >= 2 && !recent[n - 1].responded && !recent[n - 2].responded {
        // Rule 3: THE BACK-OFF EXPIRES ON A CLOCK, NOT ON A HUMAN.
        //
        // Before this, the *only* documented road out of the back-off was a recorded rating
        // flipping an ask to answered — so a household that had genuinely stopped replying was
        // never asked again until someone happened to answer, and the one path out was the flip
        // that falsified the ledger (see `ask_a_rating_may_answer`). A quiet family is not
        // necessarily a family that wants to be asked never again.
        //
        // So: while silent, ask at most once per BACKOFF_QUIET_DAYS. That is a light, self-healing
        // retry — it cannot nag (Rule 1 still caps it at one ask per day, and this caps the silent
        // case far below that), and it means the loop can resume on its own.
        let since_last = now_ms.saturating_sub(recent[n - 1].ts);
        if since_last < BACKOFF_QUIET_MS {
            return AskDecision::Skip("two silent asks in a row — backing off".to_string());
        }
    }

    AskDecision::Send
}

/// How long the two-silent-asks back-off holds before the clock reopens the gate, so the loop can
/// resume without a family member having to reply first. See Rule 3 in [`gate`].
pub const BACKOFF_QUIET_MS: i64 = 3 * 24 * 60 * 60 * 1000;

/// UTC day index (days since epoch) for an epoch-ms timestamp. Two timestamps in
/// the same UTC day share a bucket. Used only for the "one ask per day" rule.
/// Which CIVIL day an instant falls on, in the household's own timezone.
///
/// THE BUG THIS FIXES (measured live, 2026-10-05). This bucketed by UTC day, while
/// `resolve_today` picks tonight's dish by the LOCAL civil day. The dinner cron fires at
/// 01:00 UTC — which is 21:00 in America/New_York, an evening, deliberately. So every ask the
/// cron sends lands in the NEXT UTC day's bucket from an ask sent earlier the same evening, and
/// the two rules that call this both break at the same hour:
///
///   * Rule 1 ("one per day") stops seeing the earlier ask, so the house asks a SECOND time
///     about a dinner it already asked about — the nag the rule exists to prevent;
///   * `ask_a_rating_may_answer` stops matching, so a thumb given after ~20:00 local is refused
///     as being "about another evening" and the family's answer is dropped.
///
/// `tz_offset_ms` is the household's UTC offset at that instant, supplied by the caller. It is a
/// PARAMETER rather than a `Local::now()` call because this module is pure: the gate's whole
/// testability rests on being a function of its inputs, and reading the machine clock here would
/// make every test depend on the timezone of the box it runs on. Pass 0 for UTC bucketing.
fn day_bucket(ts_ms: i64, tz_offset_ms: i64) -> i64 {
    // 86_400_000 ms per day. Floor-divide so negative (pre-epoch, test-only)
    // values still bucket monotonically.
    ts_ms.saturating_add(tz_offset_ms).div_euclid(86_400_000)
}

/// Which ask a recorded rating is allowed to mark answered, if any.
///
/// THE BUG THIS REPLACES. The old rule flipped the ask with the newest `ts`, whatever it was
/// about. On a household that had gone quiet, the newest ask is not the one being rated: a
/// genuine "loved it" about *tonight's* sardines marked the ask for a **different dish ten days
/// stale** answered, and added no row for the night that actually produced the rating. The ratings
/// file and the ask ledger then disagreed about which evenings the house had asked about, and the
/// back-off gate — whose *only* documented road out is this flip — counted from a falsehood.
///
/// THE RULE. A rating may answer an ask about the SAME EVENING, and nothing else: the ask from the
/// rating's own day, or from the previous day (a family often rates this morning what they ate last
/// night). Never older than that, because an older ask cannot have produced this rating. Among the
/// eligible asks an exact dish match wins; failing that, the evening has only one ask in practice.
///
/// Returns the index of the ask to flip. `None` means nothing is eligible and the ledger must be
/// left alone — which is a correct outcome, not a failure: a rating for a night the house never
/// asked about is not evidence that it did.
pub fn ask_a_rating_may_answer(
    asks: &[AskRecord],
    rating_dish: &str,
    rating_ts: i64,
    tz_offset_ms: i64,
) -> Option<usize> {
    let want = rating_dish.trim();
    let newest_in = |day: i64| -> Option<usize> {
        let mut dish_match: Option<usize> = None;
        let mut any: Option<usize> = None;
        for (i, a) in asks.iter().enumerate() {
            if day_bucket(a.ts, tz_offset_ms) != day {
                continue;
            }
            if !want.is_empty() && a.dish.trim().eq_ignore_ascii_case(want) {
                if dish_match.is_none_or(|j| a.ts > asks[j].ts) {
                    dish_match = Some(i);
                }
            }
            if any.is_none_or(|j| a.ts > asks[j].ts) {
                any = Some(i);
            }
        }
        dish_match.or(any)
    };
    let rating_day = day_bucket(rating_ts, tz_offset_ms);
    newest_in(rating_day).or_else(|| newest_in(rating_day - 1))
}

/// Mark the ask that `rating_dish`/`rating_ts` may answer as answered, so the gate knows the
/// family engaged. Rewrites the file (it is tiny — a handful of lines per week). No-op if the file
/// is missing or empty, if nothing is eligible, or if the eligible ask is already answered.
///
/// Returns whether a flip actually happened, so a caller can report it rather than assume it.
pub fn mark_ask_answered(
    path: &Path,
    rating_dish: &str,
    rating_ts: i64,
    tz_offset_ms: i64,
) -> std::io::Result<bool> {
    let mut asks = load_asks(path);
    if asks.is_empty() {
        return Ok(false);
    }
    let Some(i) = ask_a_rating_may_answer(&asks, rating_dish, rating_ts, tz_offset_ms) else {
        return Ok(false);
    };
    if asks[i].responded {
        return Ok(false);
    }
    asks[i].responded = true;
    let body: String = asks
        .iter()
        .map(|a| a.to_json_line())
        .collect::<Vec<_>>()
        .join("\n");
    crate::atomic_file::write_atomic(path, format!("{body}\n").as_bytes())?;
    Ok(true)
}

// ---------------------------------------------------------------------------
// The listener's half of the loop: a rating-shaped reply records ITSELF
// ---------------------------------------------------------------------------
//
// (KNOWN-GAPS Finding C, closed 2026-10-06.) Until now the loop's record step was
// agent- or operator-mediated: the listener HEARD a typed 👍 perfectly well, but
// nothing handed it to the recorder, so the loop could not close without a human.
// This is the same ear-to-ledger chain `wg feedback record` performs, called by the
// listener on ordinary group traffic.

/// If `body` is a legible rating AND the ledger holds an UNANSWERED ask about this
/// evening, record it — against THE ASK'S OWN dish — and mark that ask answered.
/// `Ok(None)` means "nothing to record" and is the ordinary outcome; `Err` means
/// the append failed and the caller should say so loudly.
///
/// STRICTER THAN THE CLI ON PURPOSE. `wg feedback record` records whatever an
/// operator explicitly hands it; this fires on EVERY group message, so every gate
/// fails closed:
///   · no legible sentiment → None — "what time is dinner?" is a question, not a
///     verdict, and we never invent a rating;
///   · no ask about this evening → None — a bare 👍 with no open ask is a reaction
///     to something else in the chat, not dinner data;
///   · the newest same-evening ask already answered → None. That is the
///     idempotence the fan-out needs: four of five bot deliveries are dropped
///     upstream, a listener restart can re-deliver the same update, and none of
///     those may double-record.
///
/// The rating's dish comes from the ASK, not a plan lookup — between ask and answer
/// the plan may have rolled or been edited, and the answer must name the dish the
/// family was actually asked about.
pub fn maybe_record_rating_reply(
    root: &Path,
    rater: &str,
    body: &str,
    now_ms: i64,
    tz_offset_ms: i64,
) -> std::io::Result<Option<MealRating>> {
    // Gate 1 — legible sentiment, or this is just conversation.
    let Some((verdict, note)) = parse_rating_reply(body) else {
        return Ok(None);
    };
    let ask_log = ask_log_path_for(root);
    let asks = load_asks(&ask_log);
    // Gate 2 — an ask about THIS evening (an empty `want` deliberately asks for
    // the newest ask in the same-evening window, without pinning a dish).
    let Some(i) = ask_a_rating_may_answer(&asks, "", now_ms, tz_offset_ms) else {
        return Ok(None);
    };
    // Gate 3 — that ask must still be UNANSWERED (fan-out / re-delivery idempotence).
    let ask = &asks[i];
    if ask.responded {
        return Ok(None);
    }
    let rating = MealRating {
        ts: now_ms,
        dish: ask.dish.clone(),
        rater: rater.trim().to_string(),
        verdict,
        note,
    };
    append_rating(&feedback_path_for(root), &rating)?;
    // The family engaged — flip this ask to answered so the nag gate knows.
    // Failing to flip is reported by the `Err` path only for the append above; a
    // failed flip leaves the ask open, which errs toward asking again — the safe side.
    let _ = mark_ask_answered(&ask_log, &rating.dish, rating.ts, tz_offset_ms);
    Ok(Some(rating))
}

// ---------------------------------------------------------------------------
// Summarisation: ratings -> memory + plan briefing
// ---------------------------------------------------------------------------

/// The aggregated verdict for one dish across every rating it received.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DishVerdict {
    /// The dish name (display form of the first rating seen for it).
    pub dish: String,
    /// Sum of verdict scores — positive is a winner, negative a loser.
    pub score: i64,
    /// How many ratings contributed.
    pub count: usize,
    /// Distinct non-empty notes, in first-seen order, for colour in the briefing.
    pub notes: Vec<String>,
}

/// Case/whitespace-folded key so `"Beef Stir-fry"` and `"beef stir-fry "` are the
/// same dish when aggregating.
pub fn dish_key(dish: &str) -> String {
    dish.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Aggregate ratings into one [`DishVerdict`] per dish, sorted best-to-worst
/// (ties broken by most-rated, then by name for stability).
pub fn summarize(ratings: &[MealRating]) -> Vec<DishVerdict> {
    use std::collections::BTreeMap;
    // Preserve first-seen display name + order via an insertion index.
    let mut order: BTreeMap<String, usize> = BTreeMap::new();
    let mut acc: BTreeMap<String, DishVerdict> = BTreeMap::new();
    for (i, r) in ratings.iter().enumerate() {
        let key = dish_key(&r.dish);
        order.entry(key.clone()).or_insert(i);
        let entry = acc.entry(key).or_insert_with(|| DishVerdict {
            dish: r.dish.trim().to_string(),
            score: 0,
            count: 0,
            notes: Vec::new(),
        });
        entry.score += r.verdict.score();
        entry.count += 1;
        let note = r.note.trim();
        if !note.is_empty() && !entry.notes.iter().any(|n| n == note) {
            entry.notes.push(note.to_string());
        }
    }
    let mut out: Vec<DishVerdict> = acc.into_values().collect();
    out.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then(b.count.cmp(&a.count))
            .then(a.dish.to_lowercase().cmp(&b.dish.to_lowercase()))
    });
    out
}

/// The dishes worth repeating (net-positive score).
pub fn winners(ratings: &[MealRating]) -> Vec<DishVerdict> {
    summarize(ratings)
        .into_iter()
        .filter(|d| d.score > 0)
        .collect()
}

/// The dishes worth dropping/reworking (net-negative score).
pub fn losers(ratings: &[MealRating]) -> Vec<DishVerdict> {
    summarize(ratings)
        .into_iter()
        .filter(|d| d.score < 0)
        .collect()
}

/// Render the **plan briefing** block the Sunday drafter reads. This is the text
/// that makes the loop close: it names the winners to repeat and the losers to
/// drop, so the next draft can say "beef stir-fry is back by popular demand".
///
/// Returns an empty string when there are no ratings, so the prompt can guard
/// with a simple `if !briefing.is_empty()`.
pub fn render_plan_briefing(ratings: &[MealRating]) -> String {
    let wins = winners(ratings);
    let losses = losers(ratings);
    if wins.is_empty() && losses.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    out.push_str(
        "Last week's dinner ratings from the family — repeat the wins, retire the flops:\n",
    );
    for d in &wins {
        out.push_str(&format!(
            "- {} {} — a hit ({}). Bring it back.\n",
            Verdict::Liked.emoji(),
            d.dish,
            approving_count(d)
        ));
        if let Some(note) = d.notes.first() {
            out.push_str(&format!("    they said: \"{note}\"\n"));
        }
    }
    for d in &losses {
        out.push_str(&format!(
            "- {} {} — didn't land ({}). Drop it or rework it next week.\n",
            Verdict::Disliked.emoji(),
            d.dish,
            disapproving_count(d)
        ));
        if let Some(note) = d.notes.first() {
            out.push_str(&format!("    they said: \"{note}\"\n"));
        }
    }
    out
}

/// Render the warm one-liner that goes into Bruno's / Nora's **session summary**
/// so their conversational selves remember the family's tastes without reading
/// the file. Empty string when there's nothing to say yet.
pub fn render_session_note(ratings: &[MealRating]) -> String {
    let wins = winners(ratings);
    let losses = losers(ratings);
    if wins.is_empty() && losses.is_empty() {
        return String::new();
    }
    let mut parts: Vec<String> = Vec::new();
    if !wins.is_empty() {
        let names = join_natural(&wins.iter().map(|d| d.dish.clone()).collect::<Vec<_>>());
        parts.push(format!("they loved {names}"));
    }
    if !losses.is_empty() {
        let names = join_natural(&losses.iter().map(|d| d.dish.clone()).collect::<Vec<_>>());
        parts.push(format!("{names} fell flat — skip it for now"));
    }
    format!(
        "Cooking notes from the family: {}.",
        join_natural_clauses(&parts)
    )
}

fn approving_count(d: &DishVerdict) -> String {
    if d.count == 1 {
        "1 thumbs-up".to_string()
    } else {
        format!("{} thumbs-up", d.count)
    }
}

fn disapproving_count(d: &DishVerdict) -> String {
    if d.count == 1 {
        "1 thumbs-down".to_string()
    } else {
        format!("{} thumbs-down", d.count)
    }
}

/// `["a"]` → `"a"`, `["a","b"]` → `"a and b"`, `["a","b","c"]` → `"a, b and c"`.
fn join_natural(items: &[String]) -> String {
    match items.len() {
        0 => String::new(),
        1 => items[0].clone(),
        2 => format!("{} and {}", items[0], items[1]),
        _ => {
            let head = items[..items.len() - 1].join(", ");
            format!("{head} and {}", items[items.len() - 1])
        }
    }
}

/// Join independent clauses with "; " so the session note reads as one sentence.
fn join_natural_clauses(parts: &[String]) -> String {
    parts.join("; ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn rating(dish: &str, rater: &str, verdict: Verdict, note: &str, ts: i64) -> MealRating {
        MealRating {
            ts,
            dish: dish.to_string(),
            rater: rater.to_string(),
            verdict,
            note: note.to_string(),
        }
    }

    // ---- the ask (family voice) ----

    #[test]
    fn feedback_ask_is_family_voice_and_names_the_dish() {
        let line = compose_ask("Salmon");
        assert!(line.contains("salmon"), "should name the dish: {line}");
        assert!(
            line.contains("👍") && line.contains("👎"),
            "offers the quick path"
        );
        assert_eq!(
            line,
            "How was the salmon tonight? 👍 👎 or just tell me — I'll remember it for next week."
        );
        // No jargon leaks (docs/04).
        assert!(!line.to_lowercase().contains("task"));
        assert!(!line.contains("W29"));
        assert!(!line.contains("plans/"));
    }

    #[test]
    fn an_evening_without_cooking_is_told_from_one_with() {
        for out in [
            "Out — the kitchen gets the night off tonight",
            "No cooking — Sam's out this evening",
            "Dining out",
            "Pizza delivery",
            "Take-away",
            "Away until Sunday",
            "We’re out",
        ] {
            assert!(nobody_cooks(out), "{out}");
        }
        for dinner in [
            "Baked trout, potatoes",
            "Chicken is out of the freezer: curry",
            "Leftover risotto",
            "No-cook summer rolls",
            "Outdoor grill: sausages",
            "",
        ] {
            assert!(!nobody_cooks(dinner), "{dinner}");
        }
    }

    #[test]
    fn feedback_ask_drops_parenthetical_and_handles_empty() {
        assert!(compose_ask("Leftover risotto (flex)").contains("leftover risotto"));
        assert!(!compose_ask("Leftover risotto (flex)").contains("(flex)"));
        // A full plan slot with sides reads as just the headline dish.
        let salmon = compose_ask("Baked salmon, roasted potatoes, green beans");
        assert!(salmon.contains("baked salmon"), "{salmon}");
        assert!(!salmon.contains("potatoes"), "sides trimmed: {salmon}");
        // Empty dish still yields a warm, valid ask.
        let generic = compose_ask("   ");
        assert_eq!(
            generic,
            "How was dinner tonight? 👍 👎 or just tell me — I'll keep notes for next week."
        );
    }

    // ---- intent routing ----

    #[test]
    fn feedback_routing_reads_thumbs_up_and_down() {
        assert_eq!(parse_rating_reply("👍").unwrap().0, Verdict::Liked);
        assert_eq!(parse_rating_reply("👎").unwrap().0, Verdict::Disliked);
        // A bare thumb carries no note.
        assert_eq!(parse_rating_reply("👍").unwrap().1, "");
    }

    #[test]
    fn feedback_routing_reads_words_and_keeps_the_note() {
        assert_eq!(
            parse_rating_reply("loved it, best yet!").unwrap().0,
            Verdict::Loved
        );
        assert_eq!(
            parse_rating_reply("it was fine, meh").unwrap().0,
            Verdict::Meh
        );
        let (v, note) = parse_rating_reply("no thanks, too bland").unwrap();
        assert_eq!(v, Verdict::Disliked);
        assert_eq!(note, "no thanks, too bland");
    }

    #[test]
    fn feedback_routing_promotes_thumb_with_love_word_and_ignores_noise() {
        assert_eq!(
            parse_rating_reply("👍 amazing, so good").unwrap().0,
            Verdict::Loved
        );
        // No sentiment at all -> None, so we don't invent a rating.
        assert!(parse_rating_reply("what time is dinner?").is_none());
        assert!(parse_rating_reply("").is_none());
    }

    /// THE PARSER MUST NOT FIND A VERDICT INSIDE AN ORDINARY WORD.
    ///
    /// Measured live 2026-10-07, the first fully unattended capture of the record half: the
    /// family asked "How to cook it?" and the house wrote `verdict:"meh"` into its durable
    /// memory and flipped the ask answered — because the meh list's "ok" is a substring of
    /// "c-ok". No operator was involved; every designed stage fired correctly around a parser
    /// that read a question as a rating.
    ///
    /// The dislike cases are the dangerous half: a disliked verdict is the one that retires a
    /// dish, so "laundry day" and "badminton" could have removed food the family likes.
    #[test]
    fn an_ordinary_word_is_not_a_verdict() {
        for innocent in [
            "How to cook it?", // "ok" ⊂ cook — the live false capture
            "a cookbook",
            "laundry day", // "dry" ⊂ laundry
            "badminton",   // "bad" ⊂ badminton
            "can you book a table?",
        ] {
            assert_eq!(
                parse_rating_reply(innocent).map(|(v, _)| v),
                None,
                "{innocent:?} was read as a verdict"
            );
        }
    }

    /// A LONGER PHRASE CONSUMES THE SHORTER ONE IT CONTAINS — and only that occurrence.
    ///
    /// Word boundaries alone do not save this: in "not bad at all" BOTH "not bad" (meh) and
    /// "bad" (disliked) match at proper boundaries, and precedence resolves disliked first, so
    /// a compliment records as a dislike. The second case is the control that keeps the fix
    /// surgical: a genuine "bad" elsewhere in the same sentence must still register.
    #[test]
    fn a_compliment_containing_a_dislike_word_is_not_a_dislike() {
        assert_eq!(
            parse_rating_reply("not bad at all").map(|(v, _)| v),
            Some(Verdict::Meh),
            "a compliment was recorded as a dislike"
        );
        assert_eq!(
            parse_rating_reply("not bad, but the fish was bad").map(|(v, _)| v),
            Some(Verdict::Disliked),
            "masking the overlap swallowed a genuine dislike"
        );
    }

    /// The vocabulary still WORKS — the boundary fix must not make the parser deaf.
    #[test]
    fn the_real_vocabulary_still_registers() {
        for (reply, want) in [
            ("ok", Verdict::Meh),
            ("okay", Verdict::Meh),
            ("it was fine", Verdict::Meh),
            ("loved it", Verdict::Loved),
            ("that was bad", Verdict::Disliked),
            ("\u{1F44D}", Verdict::Liked),
        ] {
            assert_eq!(
                parse_rating_reply(reply).map(|(v, _)| v),
                Some(want),
                "{reply:?} stopped registering"
            );
        }
    }

    #[test]
    fn feedback_routing_mixed_signal_is_meh_with_note() {
        // Loves one part, hates another -> neutral, but the note carries nuance.
        let (v, note) = parse_rating_reply("loved the sauce but hated the beets").unwrap();
        assert_eq!(v, Verdict::Meh);
        assert!(note.contains("beets"));
    }

    // ---- persistence ----

    #[test]
    fn feedback_persistence_round_trips_through_jsonl() {
        let dir = tempdir().unwrap();
        let path = feedback_path_for(dir.path());
        assert_eq!(path.file_name().unwrap(), "feedback.jsonl");
        append_rating(
            &path,
            &rating("Beef stir-fry", "clara", Verdict::Loved, "more please", 10),
        )
        .unwrap();
        append_rating(
            &path,
            &rating("Beet salad", "theo", Verdict::Disliked, "", 20),
        )
        .unwrap();
        let back = load_ratings(&path);
        assert_eq!(back.len(), 2);
        assert_eq!(back[0].dish, "Beef stir-fry");
        assert_eq!(back[0].verdict, Verdict::Loved);
        assert_eq!(back[0].note, "more please");
        assert_eq!(back[1].verdict, Verdict::Disliked);
        // Missing file -> empty, not an error.
        assert!(load_ratings(&dir.path().join("nope.jsonl")).is_empty());
    }

    #[test]
    fn feedback_persistence_skips_malformed_lines() {
        let dir = tempdir().unwrap();
        let path = feedback_path_for(dir.path());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            "not json\n{\"dish\":\"Chili\",\"verdict\":\"liked\",\"rater\":\"x\",\"note\":\"\",\"ts\":1}\n\n",
        )
        .unwrap();
        let back = load_ratings(&path);
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].dish, "Chili");
    }

    // ---- nag gate / rate limits ----

    const DAY: i64 = 86_400_000;

    #[test]
    fn feedback_gate_allows_first_ask() {
        assert!(gate(&[], 5 * DAY, 0).should_send());
    }

    #[test]
    fn feedback_gate_blocks_second_ask_same_day() {
        let asks = vec![AskRecord {
            ts: 5 * DAY + 1000,
            dish: "Salmon".into(),
            responded: true,
        }];
        let d = gate(&asks, 5 * DAY + 9_000_000, 0);
        assert!(!d.should_send());
        assert!(d.reason().contains("today"));
        // A new day reopens the gate.
        assert!(gate(&asks, 6 * DAY + 1000, 0).should_send());
    }

    #[test]
    fn feedback_gate_backs_off_after_two_silent_asks() {
        // Two prior asks, both unanswered, on earlier days.
        let asks = vec![
            AskRecord {
                ts: 3 * DAY,
                dish: "Tofu".into(),
                responded: false,
            },
            AskRecord {
                ts: 4 * DAY,
                dish: "Cod".into(),
                responded: false,
            },
        ];
        let d = gate(&asks, 5 * DAY, 0);
        assert!(!d.should_send(), "should back off, not nag");
        assert!(d.reason().contains("silent") || d.reason().contains("backing off"));
    }

    #[test]
    fn feedback_gate_resumes_when_family_answered_recently() {
        // One silence then one answer: the two most recent are not both silent.
        let asks = vec![
            AskRecord {
                ts: 3 * DAY,
                dish: "Tofu".into(),
                responded: false,
            },
            AskRecord {
                ts: 4 * DAY,
                dish: "Cod".into(),
                responded: true,
            },
        ];
        assert!(gate(&asks, 5 * DAY, 0).should_send());
    }

    // ── the civil-day seam ──────────────────────────────────────────────────────────────
    // Measured live on 2026-10-05 by the first unattended cron run. All three instants below
    // are the SAME local evening in America/New_York (UTC-4), but they straddle midnight UTC
    // because the dinner cron fires at 01:00 UTC = 21:00 local, on purpose.
    const EDT: i64 = -4 * 60 * 60 * 1000;
    const ASK_1900_LOCAL: i64 = 1_791_241_200_000; // 2026-10-05 23:00Z = 19:00 EDT
    const CRON_2100_LOCAL: i64 = 1_791_248_400_000; // 2026-10-06 01:00Z = 21:00 EDT
    const RATING_2150_LOCAL: i64 = 1_791_251_400_000; // 2026-10-06 01:50Z = 21:50 EDT

    #[test]
    fn rule_1_holds_across_midnight_utc_within_one_local_evening() {
        let asks = vec![AskRecord {
            ts: ASK_1900_LOCAL,
            dish: "Cod".into(),
            responded: false,
        }];
        // The house already asked at 19:00. At 21:00 the SAME evening it must not ask again.
        assert!(
            !gate(&asks, CRON_2100_LOCAL, EDT).should_send(),
            "a second ask went out for an evening the house had already asked about"
        );
        // CONTROL — the defect, in one line: bucketing by UTC puts 19:00 and 21:00 on different
        // days, so Rule 1 stops seeing the earlier ask and the family gets nagged twice.
        assert!(
            gate(&asks, CRON_2100_LOCAL, 0).should_send(),
            "UTC bucketing was expected to show the duplicate-ask defect"
        );
        // And a genuinely new local evening still gets its ask.
        assert!(gate(&asks, CRON_2100_LOCAL + 24 * 60 * 60 * 1000, EDT).should_send());
    }

    /// WHY THE RATING FLIP WAS NEVER BROKEN BY THE UTC BUCKETING, THOUGH IT READS LIKE IT SHOULD
    /// BE. `ask_a_rating_may_answer` ends in `newest_in(rating_day).or_else(|| newest_in(rating_day
    /// - 1))` — that day-1 fallback already absorbs a midnight straddle, so a late thumb finds the
    /// evening's ask under EITHER bucketing. Only Rule 1, which has no such fallback, broke.
    ///
    /// This is pinned because the asymmetry is genuinely surprising: an auditor reading
    /// `day_bucket` alone (this one did) concludes the family's rating is dropped too, and it is
    /// not. Deleting the fallback would make that conclusion true — hence the third assertion.
    #[test]
    fn a_late_evening_rating_answers_that_evening_under_either_bucketing() {
        let asks = vec![AskRecord {
            ts: ASK_1900_LOCAL,
            dish: "Cod".into(),
            responded: false,
        }];
        // A thumb at 21:50 local is about the dinner asked about at 19:00 local.
        assert_eq!(
            ask_a_rating_may_answer(&asks, "Cod", RATING_2150_LOCAL, EDT),
            Some(0),
            "the evening's own ask was not matched"
        );
        // Unchanged by the fix: the day-1 fallback already covered the straddle.
        assert_eq!(
            ask_a_rating_may_answer(&asks, "Cod", RATING_2150_LOCAL, 0),
            Some(0),
            "UTC bucketing used to match via the day-1 fallback and must still"
        );
        // The fallback is load-bearing, not incidental: two days back is NOT an answer.
        assert_eq!(
            ask_a_rating_may_answer(
                &asks,
                "Cod",
                RATING_2150_LOCAL + 2 * 24 * 60 * 60 * 1000,
                EDT
            ),
            None,
            "a rating two evenings later must not claim this ask"
        );
    }

    #[test]
    fn feedback_gate_ask_log_round_trips_and_marks_answered() {
        let dir = tempdir().unwrap();
        let path = ask_log_path_for(dir.path());
        append_ask(
            &path,
            &AskRecord {
                ts: 3 * DAY,
                dish: "Tofu".into(),
                responded: false,
            },
        )
        .unwrap();
        append_ask(
            &path,
            &AskRecord {
                ts: 4 * DAY,
                dish: "Cod".into(),
                responded: false,
            },
        )
        .unwrap();
        // Before answering: gate backs off.
        assert!(!gate(&load_asks(&path), 5 * DAY, 0).should_send());
        // A rating for Thursday's "Cod" arrives on Friday -> it may answer Thursday's ask (the
        // ask from the rating's own day, or the previous day; a family often rates this morning
        // what they ate last night).
        assert!(mark_ask_answered(&path, "Cod", 5 * DAY, 0).unwrap());
        let asks = load_asks(&path);
        assert!(asks.iter().max_by_key(|a| a.ts).unwrap().responded);
        // Gate now reopens (most recent is answered).
        assert!(gate(&asks, 5 * DAY, 0).should_send());
    }

    /// THE BUG (KNOWN-GAPS #9, recorded 2026-08-24). A genuine "loved it" about *tonight's*
    /// sardines marked the ask for a **different dish ten days stale** as answered, and added no
    /// row for the night that actually produced the rating — so the ratings file and the ask
    /// ledger disagreed about which evenings the house had asked about, and the back-off gate,
    /// whose only documented road out is this flip, counted from a falsehood.
    #[test]
    fn a_rating_never_answers_an_ask_from_another_evening() {
        let d = tempdir().unwrap();
        let path = d.path().join("asks.jsonl");
        append_ask(
            &path,
            &AskRecord {
                ts: 1 * DAY,
                dish: "Spiced lentils and rice".into(),
                responded: false,
            },
        )
        .unwrap();
        append_ask(
            &path,
            &AskRecord {
                ts: 11 * DAY,
                dish: "Sardines".into(),
                responded: false,
            },
        )
        .unwrap();

        assert!(mark_ask_answered(&path, "Sardines", 11 * DAY, 0).unwrap());

        let asks = load_asks(&path);
        let stale = asks.iter().find(|a| a.dish.starts_with("Spiced")).unwrap();
        assert!(
            !stale.responded,
            "the ten-day-stale ask for another dish must NOT be marked answered"
        );
        assert!(
            asks.iter()
                .find(|a| a.dish == "Sardines")
                .unwrap()
                .responded,
            "tonight's ask is the one the rating answers"
        );
    }

    /// The other half of the same rule: a rating for a night the house never asked about is not
    /// evidence that it did. Leave the ledger alone rather than manufacture engagement.
    #[test]
    fn a_rating_for_a_night_never_asked_leaves_the_ledger_untouched() {
        let d = tempdir().unwrap();
        let path = d.path().join("asks.jsonl");
        append_ask(
            &path,
            &AskRecord {
                ts: 11 * DAY,
                dish: "Sardines".into(),
                responded: false,
            },
        )
        .unwrap();

        // A rating nine days later, for a dish no ask ever carried.
        assert!(
            !mark_ask_answered(&path, "Roast chicken", 20 * DAY, 0).unwrap(),
            "nothing is eligible, so nothing flips"
        );
        assert!(
            load_asks(&path).iter().all(|a| !a.responded),
            "a rating must not fake engagement on an ask it cannot answer"
        );
    }

    // ---- summarisation: the memory + the loop ----

    #[test]
    fn feedback_summary_aggregates_and_orders_winners_and_losers() {
        let ratings = vec![
            rating("Beef stir-fry", "clara", Verdict::Loved, "", 1),
            rating("beef stir-fry", "theo", Verdict::Liked, "so good", 2), // same dish, folded
            rating("Beet salad", "clara", Verdict::Disliked, "earthy", 3),
            rating("Cod bake", "theo", Verdict::Meh, "", 4),
        ];
        let summary = summarize(&ratings);
        assert_eq!(summary[0].dish, "Beef stir-fry");
        assert_eq!(summary[0].count, 2, "two ratings folded into one dish");
        assert_eq!(summary[0].score, 3);
        let w = winners(&ratings);
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].dish, "Beef stir-fry");
        let l = losers(&ratings);
        assert_eq!(l.len(), 1);
        assert_eq!(l[0].dish, "Beet salad");
    }

    #[test]
    fn feedback_plan_briefing_names_winners_and_losers_for_the_draft() {
        // The load-bearing test: a seeded fixture -> the draft-facing briefing
        // actually mentions repeating the winner and dropping the loser.
        let ratings = vec![
            rating("Beef stir-fry", "clara", Verdict::Loved, "more please", 1),
            rating("Beef stir-fry", "theo", Verdict::Liked, "", 2),
            rating("Beet salad", "clara", Verdict::Disliked, "too earthy", 3),
        ];
        let briefing = render_plan_briefing(&ratings);
        assert!(briefing.contains("Beef stir-fry"), "names the winner");
        assert!(
            briefing.to_lowercase().contains("bring it back"),
            "tells the drafter to repeat it"
        );
        assert!(briefing.contains("Beet salad"), "names the loser");
        assert!(
            briefing.to_lowercase().contains("drop") || briefing.to_lowercase().contains("rework"),
            "tells the drafter to retire it"
        );
        assert!(
            briefing.contains("more please"),
            "carries the family's own words"
        );
        // No ratings -> empty briefing (prompt guards on this).
        assert!(render_plan_briefing(&[]).is_empty());
    }

    #[test]
    fn feedback_session_note_is_one_warm_line() {
        let ratings = vec![
            rating("Beef stir-fry", "clara", Verdict::Loved, "", 1),
            rating("Beet salad", "clara", Verdict::Disliked, "", 2),
        ];
        let note = render_session_note(&ratings);
        assert!(note.to_lowercase().contains("loved"));
        assert!(note.contains("Beef stir-fry"));
        assert!(note.contains("Beet salad"));
        // Single line — no embedded newline.
        assert!(!note.contains('\n'));
        assert!(render_session_note(&[]).is_empty());
    }
    /// THE CLOCK (KNOWN-GAPS #9). Before this the ONLY road out of the back-off was a recorded
    /// rating flipping an ask — so a household that had stopped replying was never asked again,
    /// and the single path out was the flip that falsified the ledger. The back-off must expire
    /// on time by itself.
    #[test]
    fn the_backoff_expires_on_a_clock_not_on_a_reply() {
        let d = tempdir().unwrap();
        let path = d.path().join("asks.jsonl");
        for ts in [1 * DAY, 2 * DAY] {
            append_ask(
                &path,
                &AskRecord {
                    ts,
                    dish: "Sardines".into(),
                    responded: false,
                },
            )
            .unwrap();
        }
        let asks = load_asks(&path);

        // well inside the quiet period, and on its last day -> still backed off
        assert!(
            !gate(&asks, 3 * DAY, 0).should_send(),
            "one day after the second silence, the house stays quiet"
        );
        assert!(
            !gate(&asks, 2 * DAY + BACKOFF_QUIET_MS - 1, 0).should_send(),
            "the last millisecond of the quiet period is still quiet"
        );

        // the clock passes -> the loop resumes with nobody having replied
        assert!(
            gate(&asks, 2 * DAY + BACKOFF_QUIET_MS, 0).should_send(),
            "when the quiet period expires the gate reopens without a reply"
        );
    }

    /// The clock does not defeat "one ask per day": a recent ask still suppresses today's.
    #[test]
    fn the_clock_does_not_nag_within_a_day() {
        let d = tempdir().unwrap();
        let path = d.path().join("asks.jsonl");
        for ts in [1 * DAY, 2 * DAY] {
            append_ask(
                &path,
                &AskRecord {
                    ts,
                    dish: "Cod".into(),
                    responded: false,
                },
            )
            .unwrap();
        }
        // An ask TODAY, older silent ones behind it, and the clock long expired.
        append_ask(
            &path,
            &AskRecord {
                ts: 5 * DAY,
                dish: "Sardines".into(),
                responded: false,
            },
        )
        .unwrap();
        let asks = load_asks(&path);
        // Rule 1 is checked first and outranks the clock: never two asks in one day.
        assert!(
            !gate(&asks, 5 * DAY, 0).should_send(),
            "an ask already sent today still suppresses a second one, clock or no clock"
        );
    }

    // ---- the listener's half: a rating-shaped reply records ITSELF ----
    // (KNOWN-GAPS Finding C. The gates must fail closed on ordinary family traffic;
    // each test below pins one gate.)

    fn scratch_with_open_ask(now_ms: i64) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        append_ask(
            &ask_log_path_for(&root),
            &AskRecord {
                ts: now_ms - 3_600_000, // one hour ago — this same evening
                dish: "Baked salmon".into(),
                responded: false,
            },
        )
        .unwrap();
        (dir, root)
    }

    #[test]
    fn a_rating_reply_records_itself_against_the_asks_own_dish() {
        let now = 1_800_000_000_000_i64;
        let (_dir, root) = scratch_with_open_ask(now);
        let out = maybe_record_rating_reply(&root, "Theo", "👍", now, 0)
            .expect("a clean append must not error");
        let rating = out.expect("an open same-evening ask + a legible thumb must record");
        assert_eq!(
            rating.dish, "Baked salmon",
            "the dish comes from the ASK, not a plan lookup"
        );
        assert_eq!(rating.rater, "Theo");
        // And the ask flipped — the nag gate must know the family engaged.
        let asks = load_asks(&ask_log_path_for(&root));
        assert!(asks.iter().all(|a| a.responded), "the ask must be answered");
    }

    #[test]
    fn a_legible_reply_with_no_open_ask_records_nothing() {
        // A 👍 with no ask about this evening is a reaction to something else in
        // the chat — recording it would invent dinner data. (Five days old is
        // outside the same-evening window.)
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let now = 1_800_000_000_000_i64;
        append_ask(
            &ask_log_path_for(&root),
            &AskRecord {
                ts: now - 5 * 86_400_000,
                dish: "Ancient stew".into(),
                responded: false,
            },
        )
        .unwrap();
        let out = maybe_record_rating_reply(&root, "Theo", "👍", now, 0)
            .expect("a clean scan must not error");
        assert!(
            out.is_none(),
            "no open ask about this evening → nothing records"
        );
        assert!(
            load_ratings(&feedback_path_for(&root)).is_empty(),
            "no rating was invented"
        );
    }

    #[test]
    fn an_answered_ask_never_records_twice() {
        // The five-bot fan-out drops four deliveries upstream, and a listener
        // restart can re-deliver the same update. A second 👍 for an already-
        // answered ask must record NOTHING.
        let now = 1_800_000_000_000_i64;
        let (_dir, root) = scratch_with_open_ask(now);
        let first = maybe_record_rating_reply(&root, "Theo", "👍", now, 0)
            .expect("clean")
            .expect("first delivery records");
        let second = maybe_record_rating_reply(&root, "Theo", "👍", now + 1_000, 0).expect("clean");
        assert!(second.is_none(), "the re-delivery must not double-record");
        let ratings = load_ratings(&feedback_path_for(&root));
        assert_eq!(ratings.len(), 1, "exactly one rating — not two");
        assert_eq!(ratings[0].dish, first.dish);
    }

    #[test]
    fn a_reply_with_no_legible_sentiment_is_not_a_rating() {
        // "what time is dinner?" carries a question, not a verdict — and we never
        // invent a rating, even with an ask wide open.
        let now = 1_800_000_000_000_i64;
        let (_dir, root) = scratch_with_open_ask(now);
        let out = maybe_record_rating_reply(&root, "Theo", "what time is dinner?", now, 0)
            .expect("clean");
        assert!(out.is_none(), "a question is not a rating");
        assert!(load_ratings(&feedback_path_for(&root)).is_empty());
        assert!(
            !load_asks(&ask_log_path_for(&root))
                .iter()
                .any(|a| a.responded),
            "a question must not consume the ask"
        );
    }

    #[test]
    fn a_late_evening_reply_still_answers_tonights_ask() {
        // The ask went out at 21:00; the family answers at 23:30. Same civil
        // evening, and the day-straddle window must keep it answerable.
        let now = 1_800_000_000_000_i64;
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        append_ask(
            &ask_log_path_for(&root),
            &AskRecord {
                ts: now - 2 * 3_600_000, // 19:00 for a 21:00 reply
                dish: "Chickpea curry".into(),
                responded: false,
            },
        )
        .unwrap();
        let out = maybe_record_rating_reply(&root, "Theo", "loved it", now, 0)
            .expect("clean")
            .expect("the evening straddle keeps tonight's ask answerable");
        assert_eq!(out.dish, "Chickpea curry");
        assert!(
            load_asks(&ask_log_path_for(&root))
                .iter()
                .all(|a| a.responded)
        );
    }
}
