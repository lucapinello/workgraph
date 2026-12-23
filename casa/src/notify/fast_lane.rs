//! Fast lane for simple conversational plan edits.
//!
//! Every conversational ask today spawns a full agent — a worktree, a plan-file
//! edit, tests, an eval. That is the right machine for "rebalance the week around
//! Clara's travel"; it is absurd for "swap Friday to tacos", which should take a
//! minute, not twenty.
//!
//! This module is that fast lane. It classifies a chat turn against a **closed
//! set** of structured plan edits — a single meal swap / add / remove, a shopping
//! add — and, for a clean hit, applies the change **directly** to the
//! week's plan markdown (the same file the kiosk/`/week` surfaces read) within the
//! turn itself. Every edit is a pure string transform that is then **round-tripped
//! through the real plan parser** ([`super::family_plan::PlanDoc::parse`]) before
//! it is committed: if the edited document does not parse back to the change we
//! intended, we refuse and fall back rather than write a corrupt plan.
//!
//! Anything outside the closed set — or a compound ask that pairs a simple edit
//! with open-ended work ("swap Friday to tacos *and rebalance the week*") — is
//! [`Classification::Fallback`], and the caller runs the full task pipeline exactly
//! as today. The report-back for a fast-lane edit is immediate and in plain family
//! voice: `Done — tacos Friday 🌮`.
//!
//! Everything here is pure (parse/edit-from-string) except the thin
//! [`run_fast_lane`] orchestrator, which reads the current plan file, applies, and
//! writes it back atomically. The classifier and the editors take their input as
//! strings so the tests never need a live filesystem, gateway, or bot.

use crate::graph::HouseholdTask;
use regex::Regex;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use chrono::{Datelike, Duration, NaiveDate, NaiveDateTime, Weekday};

use super::family_plan::{self, CalendarEvent, PlanDoc};
use super::ownership::OwnerMap;
use super::reminder::{self, AdHocStore, CancelRequest, Reminder};
use super::shopping_overlay;

// ---------------------------------------------------------------------------
// The closed set of fast-lane operations
// ---------------------------------------------------------------------------

/// A structured, directly-appliable plan edit — the whole closed set the fast
/// lane understands. Anything a chat turn cannot be classified into one of these
/// falls back to the full task pipeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FastLaneOp {
    /// Replace a day's dinner: "swap Friday to tacos".
    MealSwap { day: Weekday, dish: String },
    /// Add a component to a day's dinner: "add roast mushrooms on Tuesday".
    MealAdd { day: Weekday, addition: String },
    /// Remove a named component from a day's dinner: "drop Monday's side salad".
    MealRemove { day: Weekday, target: String },
    /// Add an item to the shopping list: "add milk to the shopping list".
    ShoppingAdd { item: String },
    /// Take an item back OFF the shopping list: "remove AA batteries again",
    /// "take dishwasher tablets back off", "no baking soda needed after all".
    ///
    /// The live-cert P1 (task engine-shopping-language): adds persisted while every
    /// removal phrasing only COMPOSED a reply — the list could be written to but never
    /// un-written, which is exactly the asymmetry a family notices. Crossing an item
    /// off (= bought) is deliberately NOT this op: that row stays, struck through.
    ShoppingRemove { item: String },
    /// START THIS WEEK: create the plan of record the calendar-current week does
    /// not have yet, carrying the requests quoted in the ask (task
    /// `week-start-engine`). This is the only op that CREATES a plan file rather
    /// than editing one, and the only one whose failure mode is a week drafted
    /// without the thing the family asked for — so it is applied by
    /// [`super::week_start::draft_week`], which fails closed.
    WeekStart {
        /// The family's own words, quoted into the dispatched ask.
        carried: Vec<String>,
    },
}

impl FastLaneOp {
    /// A stable, PII-free label for logs and the graph node title.
    pub fn kind_label(&self) -> &'static str {
        match self {
            FastLaneOp::MealSwap { .. } => "meal-swap",
            FastLaneOp::MealAdd { .. } => "meal-add",
            FastLaneOp::MealRemove { .. } => "meal-remove",
            FastLaneOp::ShoppingAdd { .. } => "shopping-add",
            FastLaneOp::ShoppingRemove { .. } => "shopping-remove",
            FastLaneOp::WeekStart { .. } => "week-start",
        }
    }
}

/// Why a message was not fast-laned — kept distinct so the caller can log the
/// reason and so tests can assert *why* something fell through.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FallbackReason {
    /// Not one of the closed-set operations at all (open-ended ask, question,
    /// small talk, a plan change too broad to structure).
    NotASimpleEdit,
    /// It would change a dinner, but the house knows no such food: "swap Friday to shepherd's
    /// pie", and "do the laundry on Saturday" as well.
    UnknownDish,
    /// A simple edit tangled with a second, open-ended instruction — e.g.
    /// "swap Friday to tacos and rebalance the week". The whole thing goes to the
    /// full pipeline so the compound intent is honoured, not half-applied.
    Compound,
    /// About a reminder. [`super::reminder`] reads those.
    Reminder,
}

/// Why a turn is ANSWERED WITH A QUESTION instead of being applied — the safety lanes
/// the live-cert P1 demanded (task engine-shopping-language). Every one of these
/// deliberately writes NOTHING.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AskReason {
    /// The named item is not a thing you can buy ("add glorptwax to shopping") — the
    /// plausibility check does not recognize it, so we ask rather than write junk onto
    /// the family's list and confirm it as understood.
    UnknownItem,
    /// The ask is real but explicitly HELD ("don't add it yet — ask me first"). The
    /// write waits for a yes.
    HeldAsk,
    /// A mutation that named no item ("remove it", "no more needed") — we never guess
    /// which row the family meant.
    WhichItem,
}

impl AskReason {
    /// A stable, PII-free label for logs and the JSON seam.
    pub fn slug(self) -> &'static str {
        match self {
            AskReason::UnknownItem => "unknown-item",
            AskReason::HeldAsk => "held-ask",
            AskReason::WhichItem => "which-item",
        }
    }
}

/// The outcome of classifying a chat turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Classification {
    FastLane(FastLaneOp),
    /// A closed-set ask the lane OWNS but refuses to apply: `reply` is the question to
    /// send the family, and no plan file is touched. This exists because falling back to
    /// the composer for these shapes is how "Done — glorptwax on the shopping list 🛒"
    /// happened: the model answers, sounding certain, and either writes junk or claims a
    /// write that never occurred.
    Ask {
        reply: String,
        reason: AskReason,
    },
    Fallback(FallbackReason),
}

// ---------------------------------------------------------------------------
// Classification
// ---------------------------------------------------------------------------

/// Verbs that introduce an *edit* clause — used both to match an operation and,
/// crucially, to detect a compound ask (two edit clauses joined by "and"/"then").
const EDIT_VERBS: &[&str] = &[
    "swap", "change", "switch", "replace", "make", "add", "remove", "drop", "delete", "cancel",
    "skip", "remind", "reminder", "put", "buy", "ditch",
];

/// Phrases that mark an ask as too broad for the fast lane even when it opens
/// with a clean simple edit. "swap Friday to tacos **and rebalance the week**".
const COMPLEX_MARKERS: &[&str] = &[
    "rebalance",
    "re-balance",
    "rebalanc",
    "redo the",
    "re-do the",
    "replan",
    "re-plan",
    "rework",
    "reorganiz",
    "reorganis",
    "rethink",
    "overhaul",
    "shuffle the",
    "sort out the week",
    "plan the whole",
    "plan the week",
    "review the week",
    "optimi",
    "rest of the week",
    "whole week",
    "everything else",
    "the entire week",
    "around the",
    "work around",
];

/// Classify a chat turn against the closed set. Pure; `today` anchors relative
/// day words ("today", "tomorrow", "tonight").
pub fn classify(message: &str, today: NaiveDate) -> Classification {
    let text = message.trim();
    if text.is_empty() {
        return Classification::Fallback(FallbackReason::NotASimpleEdit);
    }

    // START THIS WEEK, FIRST (task `week-start-engine`). This must be tested
    // BEFORE every other shape, for two reasons. The dispatched ask carries the
    // family's original request QUOTED inside it — "…start the week. Keep what I
    // asked for: \"Set Tuesday's dinner to homemade pizza.\"" — so the ordinary
    // meal matcher would happily read that quote as a bare swap and apply it to
    // the NEWEST plan on disk, which on this exact Monday is the week that has
    // already ended: the archived-week write the offer exists to prevent. And
    // "plan the week" sits in COMPLEX_MARKERS, so the ask would otherwise fall
    // through to the composer, which cannot create a plan file at all.
    if let Some(ask) = super::week_start::detect(text) {
        return Classification::FastLane(FastLaneOp::WeekStart {
            carried: ask.carried,
        });
    }
    let s = normalize(text);

    // A broad, open-ended second clause takes the whole ask to the full pipeline,
    // even though it may open with a clean simple edit.
    if is_compound(&s) {
        return Classification::Fallback(FallbackReason::Compound);
    }

    // A wh-question ("what's for dinner on Friday?") is a query, not an edit —
    // even though it names a day. Polite imperatives ("can you swap …") do not
    // open with these words, so they are unaffected.
    if is_query(&s) {
        return Classification::Fallback(FallbackReason::NotASimpleEdit);
    }

    // Whatever else is in it: "remind me to add milk" is no change to the list.
    if is_reminder_ask(&s) {
        return Classification::Fallback(FallbackReason::Reminder);
    }

    // SHOPPING MUTATION LANGUAGE (task engine-shopping-language). Removals, negations
    // and implausible items are decided here, ahead of the meal ops which share the
    // "add"/"remove" verbs.
    if let Some(verdict) = shopping_turn(&s, today) {
        return verdict;
    }

    match match_single_op(&s, today) {
        Some(op) if is_food(&op, &s) => Classification::FastLane(op),
        Some(_) => Classification::Fallback(FallbackReason::UnknownDish),
        None => Classification::Fallback(FallbackReason::NotASimpleEdit),
    }
}

/// Whether the house may write that into the plan by itself. What the line calls the dinner is one,
/// known to the house or not. In any other line, what is added has to have some food in it. A new
/// dinner has to be nothing but food, because the one that stood there is gone then: "have squash
/// with Tom on Thursday" names some, and is no dinner. Whatever is not sure goes to a helper.
fn is_food(op: &FastLaneOp, s: &str) -> bool {
    match op {
        FastLaneOp::MealAdd { addition, .. } => {
            said_to_be_dinner(s, 1).is_some() || super::ownership::names_a_dish(addition)
        }
        FastLaneOp::MealSwap { dish, .. } => {
            said_to_be_dinner(s, 0).is_some() || super::ownership::is_only_food(dish)
        }
        _ => true,
    }
}

/// The shopping-language decision for one turn, or `None` when the turn is not about
/// the list at all (the caller then tries the meal ops, exactly as before).
///
/// This is the ENGINE half of the live-cert P1 "shopping mutation language is not safe
/// enough" and it mirrors the gateway lanes (`gatewayCore._shoppingSafetyLanes`) rule
/// for rule, over the shared vocabulary in
/// [`crate::notify::shopping_language`]:
///
/// * a HOLD ("don't add it yet — ask me first") ASKS and writes nothing;
/// * a CANCEL ("no baking soda needed after all") takes a matching item back off;
/// * a removal phrasing ("remove AA batteries again") really removes;
/// * an implausible item ("glorptwax") is ASKED about, never written;
/// * one SENTENCE yields ONE item ("we are out of olive oil—add olive oil").
///
/// Scope rules that keep it out of the meal ops' way:
/// * when the turn NAMES the list, shopping owns it;
/// * when it does not, the item must be a plausible good AND not a plan-or-list
///   ambiguous dish word, and a turn that names a weekday/meal slot is left alone.
fn shopping_turn(s: &str, today: NaiveDate) -> Option<Classification> {
    use crate::notify::shopping_language as lang;

    let list_scoped = lang::names_the_list(s);
    let day_scoped = find_weekday(s).is_some() || relative_day(s, today).is_some();

    // An UNSCOPED turn may only be a list mutation when the item is unmistakably a
    // purchase: a plausible good, not a dish word, no day named, and no trailing clause
    // that makes the sentence an ACTION rather than a row ("put the chicken in the
    // oven", "grab a bottle of wine on the way home" — both wrote junk rows before that
    // last guard existed).
    let unscoped_ok = |item: &str| -> bool {
        !item.is_empty()
            && !day_scoped
            && lang::plausible_grocery(item)
            && !lang::dish_ambiguous(item)
            && !lang::carries_trailing_clause(item)
    };

    // ── negation first: a negated ask must never reach a write ─────────────
    if let Some(neg) = lang::detect_negation(s) {
        match neg.kind {
            lang::NegationKind::Hold => {
                let item = lang::extract_item(s).map(|(i, _)| i).unwrap_or_default();
                if !list_scoped && !lang::names_supplies(s) {
                    return None;
                }
                if !item.is_empty() && !list_scoped && !unscoped_ok(&item) {
                    return None;
                }
                let reply = if item.is_empty() {
                    "Holding off — tell me when you want it on the shopping list. 🛒".to_string()
                } else {
                    format!(
                        "Holding off on {item} — say the word and it goes on the shopping list. 🛒"
                    )
                };
                return Some(Classification::Ask {
                    reply,
                    reason: AskReason::HeldAsk,
                });
            }
            lang::NegationKind::Cancel => {
                let item = if neg.item.is_empty() {
                    lang::extract_item(s).map(|(i, _)| i).unwrap_or_default()
                } else {
                    neg.item.clone()
                };
                if item.is_empty() {
                    if list_scoped {
                        return Some(Classification::Ask {
                            reply: "Which item should come off the shopping list?".to_string(),
                            reason: AskReason::WhichItem,
                        });
                    }
                    return None;
                }
                if !list_scoped && !unscoped_ok(&item) {
                    return None;
                }
                return Some(Classification::FastLane(FastLaneOp::ShoppingRemove {
                    item,
                }));
            }
        }
    }

    // ── an explicit removal phrasing ──────────────────────────────────────
    if let Some(rem) = lang::detect_remove_intent(s) {
        if rem.pronoun {
            if list_scoped {
                return Some(Classification::Ask {
                    reply: "Which item should come off the shopping list?".to_string(),
                    reason: AskReason::WhichItem,
                });
            }
            return None;
        }
        if list_scoped && !lang::plausible_grocery(&rem.item) {
            return Some(Classification::Ask {
                reply: format!(
                    "I don't see anything like \"{}\" — which item should come off the shopping list?",
                    rem.item
                ),
                reason: AskReason::WhichItem,
            });
        }
        if list_scoped || unscoped_ok(&rem.item) {
            return Some(Classification::FastLane(FastLaneOp::ShoppingRemove {
                item: rem.item,
            }));
        }
        return None;
    }

    // ── an add ────────────────────────────────────────────────────────────
    // A question is answered, not applied ("should we add olive oil?").
    if s.contains('?') {
        return None;
    }
    let (item, unknown) = lang::extract_item(s)?;
    if unknown {
        // Plausibility, not certainty: a nonsense word never lands silently. Only an
        // explicitly list-scoped ask is questioned — an unscoped sentence ("we're out
        // of ideas") stays with the composer rather than earning an absurd question.
        if !list_scoped {
            return None;
        }
        return Some(Classification::Ask {
            reply: format!(
                "I don't know what \"{item}\" is — want it on the shopping list exactly like that?"
            ),
            reason: AskReason::UnknownItem,
        });
    }
    if list_scoped || unscoped_ok(&item) {
        return Some(Classification::FastLane(FastLaneOp::ShoppingAdd { item }));
    }
    None
}

/// True for an interrogative that should be answered, not applied.
fn is_query(s: &str) -> bool {
    const OPENERS: &[&str] = &[
        "what",
        "whats",
        "when",
        "where",
        "who",
        "why",
        "which",
        "whose",
        "how ",
        "is ",
        "are ",
        "was ",
        "were ",
        "do we",
        "does ",
        "did ",
        "should we",
        "should i",
        "any ideas",
        "can we still",
    ];
    OPENERS.iter().any(|o| s.starts_with(o))
}

// ── A QUESTION IS NEVER A CHANGE ───────────────────────────────────────────
//
// The house's website has the same rule, word for word, in front of its own meal
// lane (claw3d-bridge/src/mealDecision.mjs `asksRatherThanTells`), and one table of
// lines is put to both by the smoke scenario `named_helper_same_on_both_surfaces`.
// A word added here that the website does not follow turns that scenario red.

/// A question word, wherever it stands in the line.
const ASKING_WORDS: &[&str] = &[
    "what", "what's", "whats", "which", "when", "when's", "whens", "where", "where's", "wheres",
    "who", "who's", "whos", "whom", "whose", "why", "how", "how's", "hows", "whether", "if",
    "unless",
];

/// "don't set Friday's dinner to carbonara" is the opposite of a change.
const DENYING_WORDS: &[&str] = &[
    "not",
    "never",
    "cannot",
    "don't",
    "dont",
    "doesn't",
    "doesnt",
    "didn't",
    "didnt",
    "isn't",
    "isnt",
    "aren't",
    "arent",
    "wasn't",
    "wasnt",
    "weren't",
    "werent",
    "won't",
    "wont",
    "can't",
    "cant",
    "shouldn't",
    "shouldnt",
    "wouldn't",
    "wouldnt",
    "couldn't",
    "couldnt",
    "haven't",
    "havent",
    "hasn't",
    "hasnt",
];

/// "did we swap Friday to tacos", "does Friday have a dinner": what was or is, never a command.
const REPORTING_WORDS: &[&str] = &["does", "did"];

/// As the first word these open a question.
const ASKING_FIRST_WORDS: &[&str] = &["is", "are", "was", "were", "am", "any", "anyone", "anybody"];

/// A verb that comes in front of its subject in a question …
const TURNED_VERBS: &[&str] = &[
    "do", "is", "are", "was", "were", "am", "have", "has", "had", "should", "shall", "will",
    "would", "may", "might", "must",
];

/// … and the subjects it comes in front of.
const SUBJECTS: &[&str] = &[
    "we",
    "i",
    "you",
    "they",
    "he",
    "she",
    "it",
    "there",
    "anyone",
    "anybody",
    "someone",
    "somebody",
    "everyone",
    "everybody",
];

/// Not questions: "do it Friday" and "have it on Friday" are commands, "will you …" and
/// "would you …" are requests.
const NOT_TURNED: &[(&str, &str)] = &[
    ("do", "it"),
    ("have", "it"),
    ("will", "you"),
    ("would", "you"),
];

const BE_WORDS: &[&str] = &["is", "are", "was", "were"];

/// "is the Friday dinner pizza", "is Friday still pizza": what follows the verb in a
/// question, where in "Friday's dinner is the branzino" the day or the meal comes before it.
const AFTER_BE_IN_A_QUESTION: &[&str] = &[
    "the",
    "that",
    "this",
    "a",
    "an",
    "our",
    "tonight",
    "tomorrow",
    "today",
    "dinner",
    "lunch",
    "supper",
    "breakfast",
];

const MEAL_NOUNS: &[&str] = &[
    "dinner",
    "dinners",
    "lunch",
    "lunches",
    "supper",
    "suppers",
    "breakfast",
    "meal",
    "meals",
];

const DAY_NAMES: &[&str] = &[
    "monday",
    "tuesday",
    "wednesday",
    "thursday",
    "friday",
    "saturday",
    "sunday",
    "mon",
    "tue",
    "tues",
    "wed",
    "thu",
    "thur",
    "thurs",
    "fri",
    "sat",
    "sun",
];

/// The verbs a change is made with, here or on the website.
const CHANGING_VERBS: &[&str] = &[
    "have", "do", "make", "cook", "set", "change", "swap", "switch", "put", "replace", "turn",
    "add", "remove", "drop", "skip", "cancel", "move",
];

const BETWEEN_SUBJECT_AND_VERB: &[&str] = &[
    "still", "already", "really", "actually", "just", "even", "ever", "usually", "normally",
    "always", "also", "both", "all", "now",
];

/// "can we do pasta Thursday", "could you make Friday tacos", "let's …": a request, not a report.
const REQUEST_WORDS: &[&str] = &["can", "could", "let", "lets", "let's"];

/// A day as a word of the line: the name, its plural or its possessive.
fn names_a_day(word: &str) -> bool {
    DAY_NAMES.iter().any(|day| {
        word.strip_prefix(day)
            .map(|rest| rest.is_empty() || rest == "s" || rest == "'s")
            .unwrap_or(false)
    })
}

/// The words of a line. Each keeps its apostrophe ("what's", "don't", "friday's"), straight or curly.
fn as_said(text: &str) -> Vec<String> {
    let lowered = text
        .to_lowercase()
        .replace(['\u{2018}', '\u{2019}', '\u{02bc}'], "'");
    lowered
        .split(|c: char| !(c.is_alphabetic() || c.is_numeric() || c == '\''))
        .map(|word| word.trim_matches('\'').to_string())
        .filter(|word| !word.is_empty())
        .collect()
}

/// Whether something is denied in it: "don't …", "we can't …", "never …".
pub(crate) fn denies(text: &str) -> bool {
    as_said(text)
        .iter()
        .any(|word| DENYING_WORDS.contains(&word.as_str()))
}

/// True when the line asks, denies or reports, and so is not a meal change to apply
/// at once, whatever day and verb it carries.
///
/// * **asks** — a question word anywhere, a verb turned in front of its subject
///   ("do we …", "is it …", "should I …", "is Friday …"), or "is", "are", "was",
///   "were", "any" as the first word;
/// * **denies** — "don't set Friday's dinner to carbonara";
/// * **reports** — "did", "does", or a subject in front of the changing verb: "we have
///   pizza on Friday" says what is, where "have pizza on Friday" asks for it.
///
/// A command ("swap Friday to tacos") and a request ("can we do pasta Thursday",
/// "could you make Friday tacos", "let's have tacos on Friday") stay changes. A line
/// wrongly held back costs a slower answer from a helper; a line wrongly let through
/// rewrites the family's dinner, so every doubt is settled towards holding back.
pub(crate) fn asks_rather_than_tells(text: &str) -> bool {
    let said = as_said(text);
    let w: Vec<&str> = said.iter().map(String::as_str).collect();
    let Some(first) = w.first() else {
        return false;
    };
    if ASKING_FIRST_WORDS.contains(first) {
        return true;
    }
    let at = |i: isize| -> &str {
        if i < 0 {
            ""
        } else {
            w.get(i as usize).copied().unwrap_or("")
        }
    };
    for (i, word) in w.iter().enumerate() {
        let i = i as isize;
        let next = at(i + 1);
        let before = at(i - 1);
        if ASKING_WORDS.contains(word)
            || DENYING_WORDS.contains(word)
            || REPORTING_WORDS.contains(word)
        {
            return true;
        }
        if TURNED_VERBS.contains(word)
            && SUBJECTS.contains(&next)
            && !NOT_TURNED.contains(&(*word, next))
        {
            return true;
        }
        if BE_WORDS.contains(word)
            && i > 0
            && !MEAL_NOUNS.contains(&before)
            && !names_a_day(before)
            && (AFTER_BE_IN_A_QUESTION.contains(&next) || names_a_day(next))
        {
            return true;
        }
        if (*word == "can" || *word == "could")
            && (next == "we" || next == "i")
            && at(i + 2) == "still"
        {
            return true;
        }
        if CHANGING_VERBS.contains(word) && !(*word == "have" && next == "to") {
            let mut k = i - 1;
            if k >= 0 && BETWEEN_SUBJECT_AND_VERB.contains(&at(k)) {
                k -= 1;
            }
            if k >= 0 && SUBJECTS.contains(&at(k)) && !REQUEST_WORDS.contains(&at(k - 1)) {
                return true;
            }
        }
    }
    false
}

// ── ONLY A DINNER IS A DINNER ──────────────────────────────────────────────

/// The other meals of the day. This lane writes the dinners and nothing else, so a
/// line about one of these is for a helper.
const OTHER_MEALS: &[&str] = &[
    "lunch",
    "lunches",
    "breakfast",
    "breakfasts",
    "brunch",
    "snack",
    "snacks",
];

/// "make Friday a rest day" is about a day off, not about what is eaten.
const DAY_OFF_WORDS: &[&str] = &["rest"];

/// True when the line is about something other than a dinner: the gym or the calendar
/// has it by the house's own rule for whose a line is, or it names another meal of the
/// day, or a day off. The website has the same rule
/// (claw3d-bridge/src/mealDecision.mjs `notAboutADinner`).
pub(crate) fn not_about_a_dinner(text: &str) -> bool {
    if super::ownership::is_the_gyms_or_the_calendars(text) {
        return true;
    }
    text.to_lowercase()
        .split(|c: char| !(c.is_alphabetic() || c.is_numeric()))
        .any(|word| OTHER_MEALS.contains(&word) || DAY_OFF_WORDS.contains(&word))
}

// ── ONE DINNER AT A TIME ───────────────────────────────────────────────────

/// The days by name, each with the short forms people type. "sun" is not one of them:
/// "sun-dried tomato pasta" is a dish.
const DAYS_BY_NAME: &[&[&str]] = &[
    &["monday", "mon"],
    &["tuesday", "tue", "tues"],
    &["wednesday", "wed"],
    &["thursday", "thu", "thur", "thurs"],
    &["friday", "fri"],
    &["saturday", "sat"],
    &["sunday"],
];

/// The days counted from now: "today" and "tonight" are one day, "tomorrow" another.
const DAYS_FROM_NOW: &[&[&str]] = &[&["today", "tonight"], &["tomorrow"]];

/// True when the line names two different days. This lane changes ONE dinner; a line
/// with two days asks for something between two of them — to exchange them ("swap
/// Friday and Saturday"), to copy one ("make Friday the same as Saturday"), to move one
/// ("move it from Thursday to Friday") — and that is a helper's work. The matchers took
/// the second day for part of the dish: the website wrote "and Saturday" as Friday's
/// dinner, and this lane answered "Done — same as Friday". A dish named after a day
/// ("Sunday roast" on a Friday) goes to a helper too, who writes it whole; this lane
/// wrote "roast". The website has the same rule (claw3d-bridge/src/mealDecision.mjs
/// `namesTwoDays`).
pub(crate) fn names_two_days(text: &str) -> bool {
    let lowered = text
        .to_lowercase()
        .replace(['\u{2018}', '\u{2019}', '\u{02bc}'], "'");
    let mut days: Vec<usize> = Vec::new();
    for word in lowered
        .split(|c: char| !(c.is_alphabetic() || c.is_numeric() || c == '\''))
        .map(|word| word.trim_matches('\''))
    {
        // "fridays", "friday's" and "fridays'" are Friday.
        let bare = word.strip_suffix("'s").unwrap_or(word);
        let named = |names: &&[&str]| {
            names
                .iter()
                .any(|name| bare == *name || bare.strip_suffix('s') == Some(*name))
        };
        let day = DAYS_BY_NAME.iter().position(named).or_else(|| {
            DAYS_FROM_NOW
                .iter()
                .position(named)
                .map(|i| DAYS_BY_NAME.len() + i)
        });
        if let Some(day) = day {
            if !days.contains(&day) {
                days.push(day);
            }
        }
    }
    days.len() > 1
}

/// True when this lane would apply the line to a MEAL at once: a swap, an addition or
/// a removal. The house's rule for whose a line is asks this, so that whoever plans
/// the meals is the one who says a dinner was changed, whatever words it was asked in.
pub(crate) fn changes_a_meal(message: &str) -> bool {
    matches!(
        on_any_day(message),
        Classification::FastLane(
            FastLaneOp::MealSwap { .. }
                | FastLaneOp::MealAdd { .. }
                | FastLaneOp::MealRemove { .. }
        )
    )
}

/// True when it does so if what it names is a dish. That can be anything: only somebody who has to
/// do with the meals should take it for one.
pub(crate) fn may_change_a_meal(message: &str) -> bool {
    on_any_day(message) == Classification::Fallback(FallbackReason::UnknownDish)
}

/// The date says WHICH day "tomorrow" is, never whether the line changes a meal.
fn on_any_day(message: &str) -> Classification {
    classify(message, NaiveDate::default())
}

/// True when the turn mentions reminders at all.
fn is_reminder_ask(s: &str) -> bool {
    contains_word(s, "remind")
        || contains_word(s, "reminder")
        || contains_word(s, "reminders")
        || contains_word(s, "reminding")
}

/// Lowercase, collapse whitespace, and drop a trailing courtesy so extraction
/// sees a tidy string. Dish/item casing is intentionally not preserved — a plan
/// line and the "Done — tacos Friday" report both read fine in lower case.
fn normalize(s: &str) -> String {
    s.to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// True when the ask pairs a simple edit with a second open-ended instruction,
/// or names an explicitly week-scale operation.
fn is_compound(s: &str) -> bool {
    if COMPLEX_MARKERS.iter().any(|m| s.contains(m)) {
        return true;
    }
    // Two independent edit clauses joined by a connector → mixed ask.
    let connectors = [" and ", " then ", " & ", "; ", " also ", " plus "];
    let mut segments: Vec<&str> = vec![s];
    for c in connectors {
        segments = segments.into_iter().flat_map(|seg| seg.split(c)).collect();
    }
    if segments.len() < 2 {
        return false;
    }
    let edit_segments = segments.iter().filter(|seg| segment_is_edit(seg)).count();
    edit_segments >= 2
}

/// A segment "is an edit" if it carries an edit verb, or names a weekday paired
/// with a swap preposition ("saturday to pizza") — the second half of a
/// two-swap compound with only one leading verb.
fn segment_is_edit(seg: &str) -> bool {
    let seg = seg.trim();
    if EDIT_VERBS.iter().any(|v| contains_word(seg, v)) {
        return true;
    }
    if find_weekday(seg).is_some() && (seg.contains(" to ") || seg.contains(" into ")) {
        return true;
    }
    false
}

/// Match exactly one operation on a meal, in priority order.
fn match_single_op(s: &str, today: NaiveDate) -> Option<FastLaneOp> {
    // NB shopping is NOT matched here any more: `classify` decides the whole shopping
    // lane (add / remove / ask) in `shopping_turn` before reaching this point, because a
    // safe answer is sometimes a QUESTION and this function can only return an op.
    //
    // A QUESTION IS NEVER A MEAL EDIT. `is_query` above knows a question by its first
    // word, so "hey, do we have pizza on Friday?" came this far and was written into the
    // plan as Friday's dinner ("Done — we have pizza Friday"). The three matchers below
    // look for a day and a verb anywhere in the line, so the line itself is read first.
    if asks_rather_than_tells(s) {
        return None;
    }
    // AND ONLY A DINNER IS A DINNER. The matchers take any day with something to change it
    // to: "change Friday's workout to yoga" was applied as "Done — yoga Friday", and
    // "change Saturday's lunch to soup" changed Saturday's dinner.
    if not_about_a_dinner(s) {
        return None;
    }
    // AND ONE DINNER AT A TIME: "swap Friday and Saturday" names two, and the second is
    // not a dish.
    if names_two_days(s) {
        return None;
    }
    if let Some(op) = match_meal_remove(s, today) {
        return Some(op);
    }
    if let Some(op) = match_meal_add(s, today) {
        return Some(op);
    }
    if let Some(op) = match_meal_swap(s, today) {
        return Some(op);
    }
    None
}

fn match_meal_remove(s: &str, today: NaiveDate) -> Option<FastLaneOp> {
    let verbs = [
        "remove ",
        "drop ",
        "cancel ",
        "skip ",
        "take off ",
        "get rid of ",
        "delete ",
        "ditch ",
    ];
    let (_, tail) = verbs
        .iter()
        .find_map(|v| s.split_once(v).map(|p| (v, p.1)))?;
    let day = find_weekday(s)
        .map(|(w, _)| w)
        .or_else(|| relative_day(s, today))?;
    let (_, tail) = pull_day(tail, today);
    let target = scrub_fillers(&tail);
    if target.is_empty() {
        return None;
    }
    Some(FastLaneOp::MealRemove { day, target })
}

/// Lines that say themselves that it is the dinner: "set Friday's dinner to osso buco", "add
/// garlic bread to Monday's dinner".
static SAYS_DINNER_RES: LazyLock<[Regex; 2]> = LazyLock::new(|| {
    let day = r"(?:(?:mon|tues?|wed(?:nes)?|thu(?:rs?)?|fri|sat(?:ur)?|sun)(?:day)?|today|tonight|tomorrow)(?:'s)?";
    let dinner = r"(?:dinner|supper|meal)";
    [
        format!(
            r"\b(?:set|change|swap|switch|make)\s+(?:the\s+)?(?:{day}\s+)?{dinner}(?:\s+(?:on|for)\s+{day})?\s*(?:\s(?:to|into)|:|=)\s+(.+)$"
        ),
        format!(r"\badd\s+(.+?)\s+to\s+(?:the\s+)?{day}\s+{dinner}\s*[.!]*$"),
    ]
    .map(|form| Regex::new(&form).expect("valid dinner regex"))
});

fn said_to_be_dinner(s: &str, form: usize) -> Option<String> {
    let dish = SAYS_DINNER_RES[form].captures(s)?.get(1)?;
    Some(dish.as_str().to_string())
}

fn match_meal_add(s: &str, today: NaiveDate) -> Option<FastLaneOp> {
    // Shopping already consumed list-scoped "add"s; here "add" means a dish/side.
    let (_, tail) = s.split_once("add ")?;
    let day = find_weekday(s)
        .map(|(w, _)| w)
        .or_else(|| relative_day(s, today))?;
    let said = said_to_be_dinner(s, 1);
    let (_, tail) = pull_day(said.as_deref().unwrap_or(tail), today);
    let addition = scrub_fillers(&tail);
    if addition.is_empty() {
        return None;
    }
    // Same ask → dish gate as the swap path: the addition must read like a dish
    // component, not the leftover of a raw request.
    let addition = ask_to_dish(&addition)?;
    Some(FastLaneOp::MealAdd { day, addition })
}

fn match_meal_swap(s: &str, today: NaiveDate) -> Option<FastLaneOp> {
    let day = find_weekday(s)
        .map(|(w, _)| w)
        .or_else(|| relative_day(s, today))?;
    let swap_verb = [
        "swap ", "change ", "switch ", "replace ", "make ", "cook ", "do ", "have ", "turn ",
    ]
    .iter()
    .any(|v| s.contains(v));
    // A bare " for " is too weak a signal (it appears in questions); require a
    // real swap verb or an explicit target separator.
    let has_target_prep =
        s.contains(" to ") || s.contains(" into ") || s.contains(':') || s.contains('=');
    if !swap_verb && !has_target_prep {
        return None;
    }

    // Dish extraction, most-specific separator first. Before it stands the day, or its dinner:
    // "change Friday to tacos". "He is allergic to salmon" says something else.
    let said = said_to_be_dinner(s, 0);
    let parted = [
        s.rsplit_once(" into "),
        s.rsplit_once(" to "),
        s.split_once(": "),
        s.split_once('='),
    ];
    let of_a_day = |(before, dish): (&str, &str)| {
        let last = before.split_whitespace().last()?;
        let is_it = is_day_word(last) || ["dinner", "supper", "meal"].contains(&last);
        is_it.then(|| dish.to_string())
    };
    let dish = if let Some(dish) = &said {
        dish.clone()
    } else if let Some(dish) = parted.into_iter().flatten().find_map(of_a_day) {
        dish
    } else {
        // "make friday tacos" / "friday dinner tacos" — dish is what follows the
        // day word and the leading swap verb (with an optional "dinner"/"lunch").
        let (_, after) = pull_day(s, today);
        let after = strip_leading_words(
            &after,
            &[
                "let's", "lets", "swap", "change", "switch", "replace", "make", "cook", "do",
                "have", "turn", "us",
            ],
        );
        after
            .trim_start_matches("dinner")
            .trim_start_matches("lunch")
            .trim_start_matches("supper")
            .trim()
            .to_string()
    };
    // Strip a day phrase and fillers that leaked into the dish fragment.
    let (_, dish) = pull_day(&dish, today);
    let dish = scrub_fillers(&dish);
    let dish = dish
        .trim_end_matches(" instead")
        .trim_end_matches(" for dinner")
        .trim_end_matches(" for the week")
        .trim()
        .to_string();
    if dish.is_empty() || dish == "it" {
        return None;
    }
    // Ask → dish: strip any greeting/request husk that leaked through and gate
    // on the result reading like a dish. A miss falls back to the full pipeline
    // rather than writing the raw sentence into the meal cell.
    let dish = ask_to_dish(&dish)?;
    Some(FastLaneOp::MealSwap { day, dish })
}

// ---------------------------------------------------------------------------
// Word / day / time helpers
// ---------------------------------------------------------------------------

/// Whole-word containment (so "add" does not match "ladder"). Case handled by
/// the caller having lowercased `s`.
fn contains_word(s: &str, word: &str) -> bool {
    let bytes = s.as_bytes();
    let mut start = 0;
    while let Some(pos) = s[start..].find(word) {
        let i = start + pos;
        let before_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        let after = i + word.len();
        let after_ok = after >= s.len() || !bytes[after].is_ascii_alphanumeric();
        if before_ok && after_ok {
            return true;
        }
        start = i + word.len();
    }
    false
}

/// The first weekday named in `s`, returned with the matched token's length so
/// callers can strip it.
fn find_weekday(s: &str) -> Option<(Weekday, usize)> {
    const NAMES: &[(&str, Weekday)] = &[
        ("monday", Weekday::Mon),
        ("tuesday", Weekday::Tue),
        ("wednesday", Weekday::Wed),
        ("thursday", Weekday::Thu),
        ("friday", Weekday::Fri),
        ("saturday", Weekday::Sat),
        ("sunday", Weekday::Sun),
        ("mon", Weekday::Mon),
        ("tue", Weekday::Tue),
        ("wed", Weekday::Wed),
        ("thu", Weekday::Thu),
        ("fri", Weekday::Fri),
        ("sat", Weekday::Sat),
        ("sun", Weekday::Sun),
    ];
    let mut best: Option<(usize, Weekday, usize)> = None;
    for (name, wd) in NAMES {
        // Match the word, tolerating a possessive ("friday's").
        let bytes = s.as_bytes();
        let mut start = 0;
        while let Some(pos) = s[start..].find(name) {
            let i = start + pos;
            let before_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
            let after = i + name.len();
            let after_ok = after >= s.len()
                || !bytes[after].is_ascii_alphanumeric()
                || s[after..].starts_with("'s")
                || s[after..].starts_with("day"); // "fri" inside "friday" handled by longer entry
            if before_ok && after_ok {
                if best.map(|(bi, _, _)| i < bi).unwrap_or(true) {
                    best = Some((i, *wd, name.len()));
                }
                break;
            }
            start = i + name.len();
        }
    }
    best.map(|(_, wd, len)| (wd, len))
}

/// The next occurrence of `wd` on or after `today` — a bare weekday always
/// points FORWARD. Today counts when it is that weekday ("remind me Monday",
/// said on a Monday morning, means today), so the resolution matches the
/// gateway's `resolveUpcomingWeekday` and can never land in the past.
fn upcoming_weekday(today: NaiveDate, wd: Weekday) -> NaiveDate {
    let delta =
        (wd.num_days_from_monday() as i64) - (today.weekday().num_days_from_monday() as i64);
    today + Duration::days(delta.rem_euclid(7))
}

/// A relative day word ("today"/"tonight"/"this evening" → today,
/// "tomorrow" → today+1), if present.
fn relative_day(s: &str, today: NaiveDate) -> Option<Weekday> {
    if contains_word(s, "tomorrow") {
        return Some((today + Duration::days(1)).weekday());
    }
    if contains_word(s, "today")
        || contains_word(s, "tonight")
        || s.contains("this evening")
        || s.contains("this morning")
    {
        return Some(today.weekday());
    }
    None
}

/// Pull the first day reference (named weekday or relative word) out of `frag`,
/// returning the resolved weekday and the fragment with the day phrase removed.
fn pull_day(frag: &str, today: NaiveDate) -> (Option<Weekday>, String) {
    let day = find_weekday(frag)
        .map(|(w, _)| w)
        .or_else(|| relative_day(frag, today));
    let cleaned = scrub_day_phrases(frag);
    (day, cleaned)
}

/// True when a word (tolerating a trailing possessive/punctuation) names a day.
fn is_day_word(w: &str) -> bool {
    const DAYS: &[&str] = &[
        "monday",
        "tuesday",
        "wednesday",
        "thursday",
        "friday",
        "saturday",
        "sunday",
        "mon",
        "tue",
        "wed",
        "thu",
        "fri",
        "sat",
        "sun",
        "today",
        "tonight",
        "tomorrow",
    ];
    let w = w
        .trim_end_matches(['.', ',', ':', '?', '!'])
        .trim_end_matches("'s");
    DAYS.contains(&w)
}

/// Remove day-referring tokens and any preposition that introduces them
/// ("on friday", "for tuesday", "friday's") from a fragment, word by word.
fn scrub_day_phrases(frag: &str) -> String {
    let words: Vec<&str> = frag.split_whitespace().collect();
    let preps = ["on", "for", "this", "next", "to"];
    let mut out: Vec<&str> = Vec::new();
    for (idx, w) in words.iter().enumerate() {
        if is_day_word(w) {
            continue;
        }
        // Drop a preposition only when it directly introduces a day word.
        if preps.contains(&w.to_lowercase().as_str())
            && words.get(idx + 1).map(|n| is_day_word(n)).unwrap_or(false)
        {
            continue;
        }
        out.push(w);
    }
    out.join(" ")
}

/// Strip any of `words` from the front of `frag`, repeatedly, so a leading verb
/// or filler ("make", "let's") is removed before dish extraction.
fn strip_leading_words(frag: &str, words: &[&str]) -> String {
    let mut out = frag.trim().to_string();
    let mut changed = true;
    while changed {
        changed = false;
        for w in words {
            let prefix = format!("{w} ");
            if let Some(rest) = out.strip_prefix(&prefix) {
                out = rest.trim().to_string();
                changed = true;
            }
        }
    }
    out
}

/// Strip leading articles/prepositions and trailing courtesies from an extracted
/// noun phrase.
fn scrub_fillers(s: &str) -> String {
    let mut out = s
        .trim()
        .trim_matches(|c: char| c == '.' || c == ',' || c == '!' || c == '?')
        .trim()
        .to_string();
    let leading = [
        "to ", "a ", "an ", "some ", "the ", "for ", "us ", "me ", "please ",
    ];
    let mut changed = true;
    while changed {
        changed = false;
        for l in leading {
            if let Some(rest) = out.strip_prefix(l) {
                out = rest.trim().to_string();
                changed = true;
            }
        }
    }
    let trailing = [
        " please",
        " thanks",
        " thank you",
        " tonight",
        " today",
        " this week",
    ];
    changed = true;
    while changed {
        changed = false;
        for t in trailing {
            if let Some(rest) = out.strip_suffix(t) {
                out = rest.trim().to_string();
                changed = true;
            }
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

// ---------------------------------------------------------------------------
// Ask → dish transform + semantic sanity gate
// ---------------------------------------------------------------------------
//
// The round-trip parse check ([`verify_round_trip`]) proves an edit is
// *syntactically* placeable — it parses back to the change we intended. It does
// **not** prove the dish title reads like a dish. That gap is how a raw ask like
// "hey can you swap monday with zuxxhini and tofu" once landed verbatim in a meal
// cell (marked SET): the dish extraction handed the sentence straight through and
// the round-trip check happily confirmed the sentence was in the cell.
//
// These two helpers close that gap with *semantics*: before an extracted dish is
// accepted, [`ask_to_dish`] strips the greeting / request-verb / politeness husk
// off it and [`looks_like_dish`] asserts what remains actually reads like a dish
// (no "hey"/"can you"/"please", no question mark, a sensible length). If the
// transform cannot confidently produce a dish, it returns `None` and the matcher
// falls back — the ask goes to the full pipeline rather than writing a sentence into
// the plan. Whether it is a dinner at all the matcher asks itself.

/// Leading ask-shaped tokens/phrases peeled off the front of an extracted dish
/// fragment. Greetings, polite request verbs, the swap verbs themselves, and the
/// little connectors ("with"/"to"/"for") that trail them.
const LEADING_ASK_PHRASES: &[&str] = &[
    "hey there",
    "hey",
    "hi there",
    "hi",
    "hello",
    "ok",
    "okay",
    "yo",
    "so",
    "please",
    "pls",
    "kindly",
    "just",
    "maybe",
    "actually",
    "can you",
    "could you",
    "would you",
    "can we",
    "could we",
    "will you",
    "i'd like",
    "id like",
    "i would like",
    "i want",
    "we want",
    "we'd like",
    "how about",
    "what about",
    "lets",
    "let's",
    "us to",
    "me to",
    "swap",
    "change",
    "switch",
    "replace",
    "make",
    "cook",
    "do",
    "have",
    "turn",
    "us",
    "it",
    "to",
    "into",
    "with",
    "for",
    "the",
    "a",
    "an",
    "some",
];

/// Trailing junk peeled off the end — dangling connectors and courtesy left over
/// once the day and verb are gone ("something nice **for**", "tacos **please**").
const TRAILING_ASK_JUNK: &[&str] = &[
    "for",
    "with",
    "to",
    "and",
    "or",
    "instead",
    "please",
    "thanks",
    "tonight",
    "today",
    "for dinner",
    "for the week",
];

/// Transform a raw dish fragment pulled from an ask into a clean dish title:
/// strip the leading greeting / request-verb / politeness husk and any trailing
/// dangling connector, then apply [`looks_like_dish`]. Returns `None` when it
/// cannot confidently produce something that reads like a dish, so the caller
/// falls back to the full pipeline instead of writing the raw ask.
fn ask_to_dish(raw: &str) -> Option<String> {
    let mut s = raw
        .trim()
        .trim_matches(|c: char| matches!(c, '.' | '!' | '?' | ',' | ';' | ':'))
        .trim()
        .to_lowercase();

    let mut changed = true;
    while changed {
        changed = false;
        for p in LEADING_ASK_PHRASES {
            if let Some(rest) = s.strip_prefix(&format!("{p} ")) {
                s = rest.trim().to_string();
                changed = true;
            }
        }
        for t in TRAILING_ASK_JUNK {
            if let Some(rest) = s.strip_suffix(&format!(" {t}")) {
                s = rest.trim().to_string();
                changed = true;
            } else if s == *t {
                s.clear();
                changed = true;
            }
        }
    }

    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    looks_like_dish(&s).then_some(s)
}

/// The semantic sanity gate: does `title` read like a dish rather than the raw
/// ask that produced it? Rejects empty/over-long strings, question marks,
/// leftover greeting/request markers, what is still to be found ("something without
/// pork"), and a time. Kept pure and conservative — a false reject just sends the ask
/// to the full pipeline (safe), while a false accept is exactly the
/// garbage-in-the-plan bug this closes. That it is food is asked where it is written.
fn looks_like_dish(title: &str) -> bool {
    let t = title.trim();
    if t.is_empty() || t.contains('?') {
        return false;
    }
    // A dish is a handful of words, not a sentence.
    if t.chars().count() > 60 {
        return false;
    }
    let words: Vec<String> = t
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric() && c != '\'')
        .filter(|w| !w.is_empty())
        .map(|w| w.to_string())
        .collect();
    if words.is_empty() || words.len() > 8 {
        return false;
    }

    // Single words that betray a raw ask rather than a dish.
    const BANNED_WORDS: &[&str] = &[
        "hey", "hi", "hello", "please", "pls", "thanks", "thx", "swap", "switch", "replace",
        "wanna", "gonna",
    ];
    if words.iter().any(|w| BANNED_WORDS.contains(&w.as_str())) {
        return false;
    }

    // Adjacent pairs that only appear in a request ("can you", "i want", …).
    const BANNED_BIGRAMS: &[(&str, &str)] = &[
        ("can", "you"),
        ("could", "you"),
        ("would", "you"),
        ("can", "we"),
        ("will", "you"),
        ("i", "want"),
        ("we", "want"),
        ("i'd", "like"),
        ("how", "about"),
        ("what", "about"),
        ("change", "to"),
    ];
    if words
        .windows(2)
        .any(|w| BANNED_BIGRAMS.iter().any(|(a, b)| w[0] == *a && w[1] == *b))
    {
        return false;
    }

    const STILL_TO_BE_FOUND: &[&str] = &["something", "anything", "nothing", "whatever"];
    !STILL_TO_BE_FOUND.contains(&words[0].as_str())
        && !super::shopping_language::is_pronoun_item(t)
        && !t.contains(|c: char| c.is_ascii_digit())
}

// ---------------------------------------------------------------------------
// Report-back rendering
// ---------------------------------------------------------------------------

/// The immediate, plain-voice confirmation line for an applied edit.
pub fn report_line(op: &FastLaneOp) -> String {
    match op {
        FastLaneOp::MealSwap { day, dish } => {
            format!("Done — {dish} {} {}", weekday_name(*day), dish_emoji(dish))
        }
        FastLaneOp::MealAdd { day, addition } => {
            format!(
                "Done — added {addition} to {} {}",
                weekday_name(*day),
                dish_emoji(addition)
            )
        }
        FastLaneOp::MealRemove { day, target } => {
            format!("Done — dropped {target} from {} ✂️", weekday_name(*day))
        }
        FastLaneOp::ShoppingAdd { item } => {
            format!("Done — {item} on the shopping list 🛒")
        }
        FastLaneOp::ShoppingRemove { item } => {
            format!("Done — took {item} off the shopping list ✂️")
        }
        // The week-drafting path reports with the real dates and everything it
        // preserved ([`super::week_start::report_line`]); this is the shape-only
        // line for a caller that has the op but not the drafted week.
        FastLaneOp::WeekStart { .. } => "Done — this week's plan is started 🗓️".to_string(),
    }
}

fn dish_emoji(dish: &str) -> &'static str {
    let d = dish.to_lowercase();
    if d.contains("taco") {
        "🌮"
    } else if d.contains("pizza") {
        "🍕"
    } else if d.contains("pasta") || d.contains("spaghetti") || d.contains("linguine") {
        "🍝"
    } else if d.contains("sushi") {
        "🍣"
    } else if d.contains("burger") {
        "🍔"
    } else if d.contains("salad") {
        "🥗"
    } else if d.contains("soup") {
        "🍲"
    } else if d.contains("curry") {
        "🍛"
    } else {
        "🍽️"
    }
}

fn weekday_name(w: Weekday) -> &'static str {
    match w {
        Weekday::Mon => "Monday",
        Weekday::Tue => "Tuesday",
        Weekday::Wed => "Wednesday",
        Weekday::Thu => "Thursday",
        Weekday::Fri => "Friday",
        Weekday::Sat => "Saturday",
        Weekday::Sun => "Sunday",
    }
}

fn weekday_short(w: Weekday) -> &'static str {
    match w {
        Weekday::Mon => "Mon",
        Weekday::Tue => "Tue",
        Weekday::Wed => "Wed",
        Weekday::Thu => "Thu",
        Weekday::Fri => "Fri",
        Weekday::Sat => "Sat",
        Weekday::Sun => "Sun",
    }
}

/// Does a plan's day-cell weekday WORD name `want`?
///
/// Households write both forms — `Mon 07-27` and `Monday July 27` — and both are
/// this table's own day column, so an edit must find its row either way. Matched
/// as a whole word against exactly the two spellings (never a prefix), so a first
/// cell reading "Monthly total" is not mistaken for Monday.
fn day_word_names(word: &str, want: Weekday) -> bool {
    word.eq_ignore_ascii_case(weekday_short(want)) || word.eq_ignore_ascii_case(weekday_name(want))
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FastLaneError {
    /// No plan file exists for the current week — nothing to edit directly.
    NoPlan,
    /// The referenced day has no row in the meal table.
    DayNotFound,
    /// The edit did not apply (e.g. a removal target that is not present).
    NotApplicable(String),
    /// The edited document failed to round-trip through the plan parser — the
    /// change is refused rather than written.
    RoundTrip(String),
    /// A filesystem error reading or writing the plan.
    Io(String),
}

impl std::fmt::Display for FastLaneError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FastLaneError::NoPlan => write!(f, "no plan file for the current week"),
            FastLaneError::DayNotFound => write!(f, "no meal row for that day"),
            FastLaneError::NotApplicable(m) => write!(f, "edit not applicable: {m}"),
            FastLaneError::RoundTrip(m) => write!(f, "plan round-trip failed: {m}"),
            FastLaneError::Io(m) => write!(f, "plan io error: {m}"),
        }
    }
}

// ---------------------------------------------------------------------------
// Pure edit + round-trip validation
// ---------------------------------------------------------------------------

/// How a meal row's dish cell is transformed.
enum DishEdit {
    Replace(String),
    Append(String),
    Remove(String),
}

/// Apply one fast-lane op to a plan document's markdown `content` (identified by
/// `week_code` for the parser). Returns the edited content, having **round-tripped
/// it through the real plan parser** to prove the change landed. Pure — no I/O.
pub fn apply_to_content(
    week_code: &str,
    content: &str,
    op: &FastLaneOp,
) -> Result<String, FastLaneError> {
    let edited = match op {
        FastLaneOp::MealSwap { day, dish } => {
            edit_meal_dish(content, *day, &DishEdit::Replace(dish.clone()))
                .ok_or(FastLaneError::DayNotFound)?
        }
        FastLaneOp::MealAdd { day, addition } => {
            edit_meal_dish(content, *day, &DishEdit::Append(addition.clone()))
                .ok_or(FastLaneError::DayNotFound)?
        }
        FastLaneOp::MealRemove { day, target } => {
            edit_meal_dish(content, *day, &DishEdit::Remove(target.clone())).ok_or_else(|| {
                FastLaneError::NotApplicable(format!("'{target}' not found on that day"))
            })?
        }
        FastLaneOp::ShoppingAdd { item } => add_shopping_item(content, item)
            .ok_or_else(|| FastLaneError::NotApplicable("no shopping list to add to".into()))?,
        FastLaneOp::ShoppingRemove { item } => {
            remove_shopping_item(content, item).ok_or_else(|| {
                FastLaneError::NotApplicable(format!("'{item}' is not on the shopping list"))
            })?
        }
        // Creating a week is a FILE-level draft, not a content edit — it has no
        // document to transform. [`run_fast_lane`] routes it
        // to [`super::week_start::draft_week`] before ever reaching here.
        FastLaneOp::WeekStart { .. } => {
            return Err(FastLaneError::NotApplicable(
                "starting a week creates a plan file; it is not a content edit".into(),
            ));
        }
    };

    // Round-trip: the edited document MUST parse back to the change we intended.
    let doc = PlanDoc::parse(week_code, &edited);
    verify_round_trip(&doc, op)?;
    Ok(edited)
}

/// Assert the parsed, re-read document actually reflects the operation.
fn verify_round_trip(doc: &PlanDoc, op: &FastLaneOp) -> Result<(), FastLaneError> {
    let dish_on = |wd: Weekday| -> Option<String> {
        doc.meals
            .iter()
            .find(|m| day_word_names(&m.weekday, wd))
            .map(|m| m.dish.to_lowercase())
    };
    match op {
        FastLaneOp::MealSwap { day, dish } => {
            let got = dish_on(*day).ok_or(FastLaneError::DayNotFound)?;
            if !got.contains(&dish.to_lowercase()) {
                return Err(FastLaneError::RoundTrip(format!(
                    "swapped dish '{dish}' absent after re-parse (got '{got}')"
                )));
            }
        }
        FastLaneOp::MealAdd { day, addition } => {
            let got = dish_on(*day).ok_or(FastLaneError::DayNotFound)?;
            if !got.contains(&addition.to_lowercase()) {
                return Err(FastLaneError::RoundTrip(format!(
                    "addition '{addition}' absent after re-parse (got '{got}')"
                )));
            }
        }
        FastLaneOp::MealRemove { day, target } => {
            let got = dish_on(*day).ok_or(FastLaneError::DayNotFound)?;
            if got.contains(&target.to_lowercase()) {
                return Err(FastLaneError::RoundTrip(format!(
                    "removal target '{target}' still present after re-parse (got '{got}')"
                )));
            }
        }
        FastLaneOp::ShoppingAdd { item } => {
            let present = doc
                .shopping
                .iter()
                .flat_map(|sec| sec.items.iter())
                .any(|it| it.to_lowercase().contains(&item.to_lowercase()));
            if !present {
                return Err(FastLaneError::RoundTrip(format!(
                    "item '{item}' absent from shopping list after re-parse"
                )));
            }
        }
        FastLaneOp::ShoppingRemove { item } => {
            // The removed row must be GONE after the re-parse — matched exactly the way
            // the removal found it (fuzzy, so "batteries" clears "AA batteries ×4"),
            // never a bare substring that would call a miss a success.
            let still_there = doc
                .shopping
                .iter()
                .flat_map(|sec| sec.items.iter())
                .any(|it| crate::notify::shopping_language::same_item(it, item));
            if still_there {
                return Err(FastLaneError::RoundTrip(format!(
                    "'{item}' is still on the shopping list after re-parse"
                )));
            }
        }
        // A drafted week is verified against the file that was WRITTEN, by
        // [`super::week_start::draft_week`] — including that every carried
        // request survived into it. There is no in-document edit to re-check
        // here; `apply_to_content` refuses this op before it can reach us.
        FastLaneOp::WeekStart { .. } => {}
    }
    Ok(())
}

/// Edit the dish cell of the first meal-table row whose day matches `day`.
/// Returns `None` when there is no such row (or nothing to remove).
fn edit_meal_dish(content: &str, day: Weekday, edit: &DishEdit) -> Option<String> {
    let mut in_meals = false;
    let mut out: Vec<String> = Vec::new();
    let mut applied = false;

    for line in content.lines() {
        let trimmed = line.trim();
        if let Some(h2) = trimmed.strip_prefix("## ") {
            in_meals = family_plan::is_meals_section_heading(h2);
            out.push(line.to_string());
            continue;
        }
        if in_meals && !applied && trimmed.starts_with('|') {
            if let Some(cells) = split_cells(trimmed) {
                let day_cell = cells.first().map(|c| c.to_lowercase()).unwrap_or_default();
                let is_row = cells.len() >= 3
                    && day_cell
                        .split_whitespace()
                        .next()
                        .map(|w| day_word_names(w, day))
                        .unwrap_or(false);
                if is_row {
                    let mut cells = cells;
                    let dish = cells[2].trim().to_string();
                    let new_dish = match edit {
                        DishEdit::Replace(d) => d.clone(),
                        DishEdit::Append(a) => format!("{dish} + {a}"),
                        DishEdit::Remove(t) => remove_component(&dish, t)?,
                    };
                    cells[2] = new_dish;
                    // A swapped dish makes any per-dish note (e.g. the iron note)
                    // stale — blank it to the plan's own "no note" marker.
                    if matches!(edit, DishEdit::Replace(_)) && cells.len() >= 5 {
                        cells[4] = "—".to_string();
                    }
                    out.push(render_row(&cells));
                    applied = true;
                    continue;
                }
            }
        }
        out.push(line.to_string());
    }

    if applied {
        Some(out.join("\n") + if content.ends_with('\n') { "\n" } else { "" })
    } else {
        None
    }
}

/// Remove a named component from a dish string, trimming the joining separator.
/// Returns `None` when the target is not present or removing it empties the dish.
fn remove_component(dish: &str, target: &str) -> Option<String> {
    let low = dish.to_lowercase();
    let t = target.to_lowercase();
    let idx = low.find(&t)?;
    let end = idx + t.len();
    // Absorb an adjacent separator so we don't leave "a, " or " + " dangling.
    let (mut lo, mut hi) = (idx, end);
    let bytes = dish.as_bytes();
    // Leading " + " / ", " / " and ".
    for sep in [" + ", ", ", " and "] {
        if lo >= sep.len() && dish[..lo].to_lowercase().ends_with(sep) {
            lo -= sep.len();
            break;
        }
    }
    // Trailing separator if we removed a leading item.
    if lo == idx {
        for sep in [" + ", ", ", " and "] {
            if dish[hi..].to_lowercase().starts_with(sep) {
                hi += sep.len();
                break;
            }
        }
    }
    let _ = bytes;
    let mut result = String::new();
    result.push_str(&dish[..lo]);
    result.push_str(&dish[hi..]);
    let result = result.trim().trim_end_matches(',').trim().to_string();
    if result.is_empty() || result.to_lowercase() == low {
        None
    } else {
        Some(result)
    }
}

/// Append `item` as a bullet under the first `###` store section of the shopping
/// list. Returns `None` when there is no shopping section to add to.
fn add_shopping_item(content: &str, item: &str) -> Option<String> {
    let mut in_shopping = false;
    let mut seen_section = false;
    let mut inserted = false;
    let mut out: Vec<String> = Vec::new();
    let lines: Vec<&str> = content.lines().collect();

    for (i, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if let Some(h2) = trimmed.strip_prefix("## ") {
            // Leaving the shopping section before inserting? Insert now.
            if in_shopping && seen_section && !inserted {
                out.push(format!("- {item}"));
                inserted = true;
            }
            in_shopping = h2.to_lowercase().contains("shopping");
            seen_section = false;
            out.push(line.to_string());
            continue;
        }
        if in_shopping && trimmed.starts_with("### ") {
            seen_section = true;
        }
        out.push(line.to_string());
        // Insert after the last bullet of the first store section: when the next
        // line is no longer a bullet and we're inside the first section.
        if in_shopping && seen_section && !inserted && trimmed.starts_with("- ") {
            let next_is_bullet = lines
                .get(i + 1)
                .map(|l| l.trim().starts_with("- "))
                .unwrap_or(false);
            if !next_is_bullet {
                out.push(format!("- {item}"));
                inserted = true;
            }
        }
    }
    if in_shopping && seen_section && !inserted {
        out.push(format!("- {item}"));
        inserted = true;
    }
    if inserted {
        Some(out.join("\n") + if content.ends_with('\n') { "\n" } else { "" })
    } else {
        None
    }
}

/// Drop the bullet naming `item` from the shopping list. Returns `None` when no row
/// matches — the caller then answers honestly ("I don't see X on the list") instead of
/// claiming a removal that never happened.
///
/// Matching is the SAME fuzzy item match the gateway's remove path uses
/// ([`crate::notify::shopping_language::same_item`]), so a conversational "take the
/// batteries off" clears the plan's "AA batteries ×4 (Sat)" row. Only ONE row comes off
/// per ask — the first match — so a plural noun cannot quietly empty a section.
fn remove_shopping_item(content: &str, item: &str) -> Option<String> {
    use crate::notify::shopping_language::same_item;

    let mut in_shopping = false;
    let mut removed = false;
    let mut out: Vec<String> = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if let Some(h2) = trimmed.strip_prefix("## ") {
            in_shopping = h2.to_lowercase().contains("shopping");
            out.push(line.to_string());
            continue;
        }
        if !removed && in_shopping {
            if let Some(bullet) = trimmed.strip_prefix("- ") {
                if same_item(bullet, item) {
                    removed = true;
                    continue;
                }
            }
        }
        out.push(line.to_string());
    }
    if removed {
        Some(out.join("\n") + if content.ends_with('\n') { "\n" } else { "" })
    } else {
        None
    }
}

/// The reminders of a plan, from `today` on, that can be meant: the line each stands on, and the row.
fn matching_reminder_rows(
    plan: &PlanFile,
    wish: &CancelRequest,
    today: NaiveDate,
) -> Vec<(usize, CalendarEvent)> {
    let meant = |row: &CalendarEvent| {
        let coming = row.date.filter(|date| *date >= today);
        reminder::is_reminder_event(&row.event)
            && coming.is_some_and(|date| wish.can_mean(date, &row.event))
    };
    let mut in_calendar = false;
    let mut hits = Vec::new();
    for (i, line) in plan.content.lines().enumerate() {
        if let Some(h2) = line.trim().strip_prefix("## ") {
            in_calendar = h2.to_lowercase().contains("calendar");
        } else if in_calendar {
            let row = PlanDoc::parse(&plan.week_code, &format!("## Calendar\n{line}"));
            hits.extend(row.calendar.into_iter().filter(meant).map(|row| (i, row)));
        } else {
            in_calendar = family_plan::begins_the_calendar(line.trim());
        }
    }
    hits
}

/// Split a markdown table row `| a | b | c |` into its cell strings (trimmed).
fn split_cells(line: &str) -> Option<Vec<String>> {
    if !line.starts_with('|') {
        return None;
    }
    let inner = line.trim().trim_matches('|');
    Some(inner.split('|').map(|c| c.trim().to_string()).collect())
}

/// Re-render a table row from trimmed cells.
fn render_row(cells: &[String]) -> String {
    format!("| {} |", cells.join(" | "))
}

// ---------------------------------------------------------------------------
// File-level orchestrator
// ---------------------------------------------------------------------------

/// The result of a fast-lane attempt against the live plan file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FastLaneResult {
    /// The edit was applied directly; `report` is the immediate confirmation.
    Applied {
        report: String,
        op: FastLaneOp,
        week_code: String,
    },
    /// The lane OWNED the turn and deliberately wrote NOTHING: an implausible item, a
    /// held ask, or a removal that matched no row. `reply` is the honest question/line to
    /// send; the plan file was not touched. The caller must NOT also run the composer —
    /// that is precisely how a refusal turned back into a confident fabrication.
    Answered { reply: String, lane: String },
    /// Not a fast-lane ask (or the direct edit could not be applied) — the caller
    /// runs the full task pipeline as today. `reason` is for logging only.
    Fallback { reason: String },
}

/// The weeks whose shopping overlay a FAMILY delta addresses, in the gateway's own precedence —
/// `overlayWeekKey` is `normalizeWeekKey(entry.file) || normalizeWeekKey(entry.plan?.weekKey) ||
/// fallback`, i.e. the week code of the plan for this week, then the calendar week. Derived once
/// here so the add and the remove can never disagree about which week's overlay they are talking
/// about: an add that lands in one week's file and a remove that looks in another is a silent
/// no-op.
///
/// Without a plan for this week it is the calendar week, never the week of the last plan: that
/// list is over, and what is added to it after the gateway has carried it over is never seen.
///
/// Returns `(candidates, week_code)`, where `week_code` is what a report should name.
fn shopping_delta_weeks(root: &Path, today: NaiveDate) -> (Vec<String>, String) {
    use chrono::Datelike as _;
    let iso = today.iso_week();
    let today_iso = format!("{}-W{:02}", iso.year(), iso.week());
    match plan_file_for(root, today) {
        Some((_, week)) => (vec![week.clone(), today_iso], week),
        None => (vec![today_iso.clone()], today_iso),
    }
}

/// The plan file for the week `day` is in, and its week code. `None` when nobody has made one: a
/// change for that day has nowhere to go, and must not end up on the same weekday of some older
/// plan.
///
/// GATED BY THE SHARED CANDIDACY RULE ([`family_plan::load_plans`]). This lane does not merely
/// READ the file it picks — it rewrites it: a meal swap that landed inside `<week>-nora-review.md`
/// or a parked `-dinner-suggestions` note would be round-trip verified there, and be reported to
/// the family as applied while the plan of record never changed.
fn plan_file_for(root: &Path, day: NaiveDate) -> Option<(PathBuf, String)> {
    let plans = family_plan::load_plans(root);
    let plan = family_plan::plan_for(&plans, day)?;
    Some((plan.path.clone(), plan.week_code.clone()))
}

/// The plans that can hold a reminder to come, this week's and later ones, with their content.
fn plans_from(root: &Path, today: NaiveDate) -> std::io::Result<Vec<PlanFile>> {
    family_plan::load_plans(root)
        .into_iter()
        .filter(|plan| plan.end.is_some_and(|end| end >= today))
        .map(|plan| {
            Ok(PlanFile {
                content: std::fs::read_to_string(&plan.path)?,
                path: plan.path,
                week_code: plan.week_code,
            })
        })
        .collect()
}

struct PlanFile {
    path: PathBuf,
    week_code: String,
    content: String,
}

/// Attempt the fast lane end-to-end against the live plan file under `root`.
///
/// Classifies `message`; on a clean hit, edits the current week's plan file in
/// place (round-trip validated) and returns [`FastLaneResult::Applied`] with the
/// immediate report. Any miss — not a simple edit, a compound ask, a missing
/// plan, an edit that would not round-trip — returns [`FastLaneResult::Fallback`]
/// and the caller runs the full pipeline exactly as today.
pub fn run_fast_lane(root: &Path, message: &str, today: NaiveDate) -> FastLaneResult {
    let op = match classify(message, today) {
        Classification::FastLane(op) => op,
        // A safety lane owns the turn and writes nothing (task engine-shopping-language).
        Classification::Ask { reply, reason } => {
            return FastLaneResult::Answered {
                reply,
                lane: reason.slug().to_string(),
            };
        }
        Classification::Fallback(reason) => {
            return FastLaneResult::Fallback {
                reason: format!("{reason:?}"),
            };
        }
    };

    // START THIS WEEK (task `week-start-engine`). The one op that CREATES a plan
    // of record rather than editing one, so it runs before the current-plan
    // lookup below — which on this exact Monday would hand back the week that has
    // already ended. `draft_week` assembles, edits and verifies the document in
    // memory and writes only when every carried request has landed, so a week is
    // never drafted without the thing the family asked for.
    if let FastLaneOp::WeekStart { carried } = &op {
        use super::week_start::{self, WeekStartError};
        let ask = week_start::WeekStartAsk {
            carried: carried.clone(),
        };
        return match week_start::draft_week(root, today, &ask) {
            Ok(drafted) => FastLaneResult::Applied {
                report: week_start::report_line(&drafted),
                week_code: drafted.week_code.clone(),
                op,
            },
            // Already set up: answer honestly and write nothing. Never an
            // overwrite — a second "yes", or a dispatcher refire, must not erase
            // a week the family has already filled in.
            Err(WeekStartError::AlreadyPlanned { .. }) => FastLaneResult::Answered {
                reply: week_start::already_planned_line(),
                lane: "week-already-started".to_string(),
            },
            // The request the family carried could not be put into the new week.
            // Nothing was written; the heavy planning pipeline takes the turn, so
            // the ask is answered by something that CAN honour it — rather than a
            // week landing on disk with the request silently dropped.
            Err(e) => FastLaneResult::Fallback {
                reason: format!("week-start not applied ({e}) — deferring to full pipeline"),
            },
        };
    }

    // ── A FAMILY SHOPPING ADD IS A DELTA, NOT A PLAN EDIT (KNOWN-GAPS #7) ───────────
    //
    // The shopping list has TWO representations and they are not interchangeable. The plan's
    // `## 4. Shopping list` is DERIVED — the planner's list, regenerated whenever the week is
    // rewritten. The per-week OVERLAY (`.casa/shopping/<week>.json`, `added[]`) is the DURABLE
    // record of what the FAMILY put there, and it exists for exactly one reason: so a manual item
    // survives that regeneration (`shoppingStore.mjs`'s own header says so).
    //
    // This lane used to write the family's item into the derived side. So an item jotted from a
    // phone was erased by the next plan rewrite, while the same item added on the kiosk — which
    // goes through the gateway to the overlay — was safe. Two surfaces, two stores, and only one
    // of them durable.
    //
    // Which is right is not a judgement call: `docs/42` §1 already names the overlay as the store
    // the `week-mutation` lock protects, and names Telegram as one of its writers. The engine was
    // simply not behaving like the writer the contract already described.
    //
    // Intercepting HERE and not in the Telegram listener is deliberate: `run_fast_lane` is the
    // single mutating entry, so the listener, the voice note and the web plan-editor all get the
    // durable store from this one seam, and no surface has to remember which store to use. That is
    // the general rule this bug is a case of — a surface emits intent, the operation owns the
    // store — and putting the store choice at the seam is what makes it hold for surfaces that do
    // not exist yet.
    //
    // It runs BEFORE the plan lookup below, because adding to the shopping list does not need a
    // plan to exist; requiring one would fail the family's request for a reason unrelated to it.
    if let FastLaneOp::ShoppingAdd { item } = &op {
        // The ISO week of TODAY is the honest fallback; the plan's own week code wins when a plan
        // exists, because that is the identity the gateway's `overlayWeekKey` derives
        // (`normalizeWeekKey(entry.file) || normalizeWeekKey(entry.plan?.weekKey) || fallback`).
        let (owned, week_code) = shopping_delta_weeks(root, today);
        let candidates: Vec<&str> = owned.iter().map(String::as_str).collect();

        return match shopping_overlay::add_item(root, &candidates, item, None, None) {
            Ok(_) => FastLaneResult::Applied {
                // The SAME line the family has always seen — only the store changed.
                report: report_line(&op),
                op,
                week_code,
            },
            // Fail CLOSED, like every other lock refusal here: if the overlay cannot be written
            // we do not quietly fall back to the derived side and claim success — that would
            // reproduce the original bug under a lock refusal, which is the hardest case to see.
            Err(e) => FastLaneResult::Fallback {
                reason: format!("shopping overlay not written: {e}"),
            },
        };
    }

    // ── THE OTHER HALF OF THE ROUND-TRIP ────────────────────────────────────────────
    //
    // An add that goes to the overlay and a remove that edits the plan is not half a fix, it is a
    // worse bug than the one it replaces: the house confirms "olive oil on the list", and then the
    // family says "take the olive oil off" and it answers that it was never there. Both directions
    // must share a store, so the overlay is consulted FIRST.
    //
    // `Ok(None)` is the discriminator, and it is deliberately not an error: it means the overlay
    // does not hold this row — so the request is about a GENERATED plan row, which the plan path
    // below is still the right writer for. The two stores do not overlap, so this is a decision
    // about which one owns a row, never a race between them.
    if let FastLaneOp::ShoppingRemove { item } = &op {
        let (owned, week_code) = shopping_delta_weeks(root, today);
        let candidates: Vec<&str> = owned.iter().map(String::as_str).collect();
        let removed = shopping_overlay::remove_item(root, &candidates, item).and_then(|found| {
            // It can still be on the list it was written on, some weeks ago.
            match shopping_overlay::carried_from(root, &owned[0]) {
                Some(earlier) if found.is_none() => {
                    shopping_overlay::remove_item(root, &[&earlier], item)
                }
                _ => Ok(found),
            }
        });
        match removed {
            Ok(Some(_)) => {
                return FastLaneResult::Applied {
                    report: report_line(&op),
                    op,
                    week_code,
                };
            }
            // A generated row: fall through to the plan edit below, unchanged.
            Ok(None) => {}
            // Fail CLOSED — never silently edit the generated side and claim the delta was undone.
            Err(e) => {
                return FastLaneResult::Fallback {
                    reason: format!("shopping overlay unavailable: {e}"),
                };
            }
        }
    }

    // A day is the coming one: "swap Monday to tacos", said on a Saturday, is about the next
    // plan and not about the dinner they had five days ago. Without a plan for that week there is
    // nothing to change, and the composer says so.
    let located = match &op {
        FastLaneOp::MealSwap { day, .. }
        | FastLaneOp::MealAdd { day, .. }
        | FastLaneOp::MealRemove { day, .. } => plan_file_for(root, upcoming_weekday(today, *day)),
        _ => plan_file_for(root, today),
    };
    let Some((path, week_code)) = located else {
        return FastLaneResult::Fallback {
            reason: "nobody has made a plan for that week".into(),
        };
    };

    // THE READ-MODIFY-WRITE OF A PLAN FILE IS ONE TRANSACTION, and this process is
    // not its only writer: the gateway's WeekAdapter, a second tab, and the Sunday
    // draft integrator all rewrite the same bytes from other processes. Reading
    // outside the section and writing inside it would still lose an update — the
    // edit would be applied to a version of the week that no longer exists — so
    // the read, the edit and the write are all inside it (docs/42 §1, §7).
    //
    // FAIL CLOSED (§3): a lock we could not take means nothing is written, and the
    // family is told so plainly. Falling through to the heavy pipeline here would
    // be a fail-open with extra steps.
    let locked = super::project_lock::with_week_mutation_lock(root, || {
        let content = match std::fs::read_to_string(&path) {
            Ok(c) => c,
            Err(e) => {
                return FastLaneResult::Fallback {
                    reason: format!("read plan: {e}"),
                };
            }
        };

        match apply_to_content(&week_code, &content, &op) {
            Ok(edited) => {
                if let Err(e) = crate::atomic_file::write_atomic(&path, edited.as_bytes()) {
                    return FastLaneResult::Fallback {
                        reason: format!("write plan: {e}"),
                    };
                }
                FastLaneResult::Applied {
                    report: report_line(&op),
                    op,
                    week_code,
                }
            }
            // A removal that matched no row is ANSWERED honestly, not handed to the
            // composer: "took it off" for a row that was never there is the same lie in the
            // other direction (task engine-shopping-language).
            Err(FastLaneError::NotApplicable(_)) => match &op {
                FastLaneOp::ShoppingRemove { item } => FastLaneResult::Answered {
                    reply: format!(
                        "I don't see {item} on the shopping list — nothing to take off. Want me to add it instead?"
                    ),
                    lane: "nothing-to-remove".to_string(),
                },
                _ => FastLaneResult::Fallback {
                    reason: "direct edit not applicable — deferring to full pipeline".to_string(),
                },
            },
            Err(e) => FastLaneResult::Fallback {
                reason: format!("direct edit refused ({e}) — deferring to full pipeline"),
            },
        }
    });
    match locked {
        // A retained release does not undo the edit — the plan was rewritten
        // under the held lock — and `with_project_lock` has already named it for
        // a human. The discard is spelled out rather than implicit.
        Ok(completed) => completed.regardless_of_release(),
        Err(refusal) => FastLaneResult::Answered {
            // Nothing was saved, and saying so is the whole point: a refusal the
            // family can see and repeat beats a write nobody serialised. This is
            // NOT staleness — nothing was stale, the write simply did not happen.
            reply: "Someone else is changing this week's plan right now, so I didn't save that. \
                    Give it a moment and say it again."
                .to_string(),
            lane: if refusal.retryable() {
                "week-lock-busy".to_string()
            } else {
                "week-lock-unavailable".to_string()
            },
        },
    }
}

/// The line the family gets when a cancel points at more than one live reminder.
///
/// Plain and specific: it says nothing went, and it asks for the one detail that
/// would settle it. It must never read like a confirmation.
fn ambiguous_cancel_line(target: &str, day: Option<Weekday>) -> String {
    let named = match (target.trim().is_empty(), day) {
        (false, _) => format!(" about {}", target.trim()),
        (true, Some(d)) => format!(" for {}", weekday_name(d)),
        (true, None) => String::new(),
    };
    format!(
        "You have more than one reminder{named} coming up, so I haven't cancelled anything yet. \
         Which one did you mean — tell me the day or a few more words from it?"
    )
}

/// A reminder that is off, and who else is told so.
#[derive(Debug, PartialEq, Eq)]
pub struct Cancelled {
    pub what: String,
    pub told: Vec<String>,
}

/// Take EXACTLY ONE reminder off, or none, whether it stands in a plan or somebody asked for it.
///
/// Counting and removing both happen under the lock of the week: whoever else changes a plan waits.
///
/// * One is meant: it is off, and whoever else counted on it is told ([`reminder::cancelled_notes`]).
/// * More than one: nothing is touched, and `Err` is the question to ask them.
/// * None, or one that could not be removed: `None`, and a helper has the line.
pub fn cancel_one_reminder(
    root: &Path,
    wish: &CancelRequest,
    by: &str,
    now: NaiveDateTime,
    members: &[String],
    owners: &OwnerMap,
) -> Option<Result<Cancelled, String>> {
    let locked = super::project_lock::with_week_mutation_lock(root, || {
        // A plan that cannot be read may hold another one that is meant.
        let plans = plans_from(root, now.date()).ok()?;
        let in_a_plan = plans.iter().flat_map(|plan| {
            let rows = matching_reminder_rows(plan, wish, now.date());
            rows.into_iter().map(move |(line, row)| (plan, line, row))
        });
        let in_a_plan: Vec<_> = in_a_plan.collect();
        let path = AdHocStore::path(root);
        let mut store = AdHocStore::load(&path);
        let asked_for = store.matching(wish, now).len();

        let (what, notes) = match (in_a_plan.as_slice(), asked_for) {
            ([], 0) => return None,
            ([], 1) => {
                let gone = store.cancel(wish, now).ok()??;
                let (what, _) = reminder::asked_by(&gone.text);
                (what.to_string(), reminder::cancelled_notes(&gone, by, now))
            }
            ([(plan, line, row)], 0) => {
                let lines = plan.content.split_inclusive('\n').enumerate();
                let left: String = lines.filter(|(i, _)| i != line).map(|(_, l)| l).collect();
                if let Err(e) = crate::atomic_file::write_atomic(&plan.path, left.as_bytes()) {
                    eprintln!("Failed to take a reminder out of the plan: {e}");
                    return None;
                }
                let gone = Reminder::from_calendar_event(&plan.week_code, row, members, owners);
                let notes = gone
                    .filter(|gone| gone.due > now)
                    .map(|gone| reminder::cancelled_notes(&gone, by, now));
                let what = reminder::clean_reminder_body(&row.event);
                (what, notes.unwrap_or_default())
            }
            _ => return Some(Err(ambiguous_cancel_line(&wish.target, wish.day))),
        };
        let told: Vec<_> = notes.iter().map(|note| note.recipient.clone()).collect();
        for note in notes {
            store.add(note);
        }
        if asked_for == 1 || !told.is_empty() {
            if let Err(e) = store.save(&path) {
                eprintln!("Failed to persist the reminder cancellation: {e}");
                return None;
            }
        }
        Some(Ok(Cancelled { what, told }))
    });
    match locked {
        Ok(completed) => completed.regardless_of_release(),
        // Nothing was counted, so nothing is gone.
        Err(_) => Some(Err(
            "Someone else is changing this week's plan right now, so I didn't cancel that. \
             Give it a moment and say it again."
                .to_string(),
        )),
    }
}

/// Record a fast-lane edit as a brief `queued → done` node in the work graph so
/// the change still shows up in the constellation/timeline with its origin — the
/// same visibility a full-pipeline ask gets, minus the twenty minutes.
///
/// Best-effort: a graph write failure never blocks the (already-applied) edit or
/// its report.
pub fn stamp_graph_node(
    workgraph_dir: &Path,
    origin: &crate::graph::TaskOrigin,
    op: &FastLaneOp,
    report: &str,
) {
    use crate::graph::{CompletionContract, Node, Status, Task};
    let title = format!("Fast-lane {}: {report}", op.kind_label());
    let now = chrono::Local::now()
        .naive_local()
        .format("%Y-%m-%dT%H:%M:%S")
        .to_string();
    let _ = crate::graph::edit(workgraph_dir, |graph| {
        let id =
            crate::notify::lifecycle::derive_task_id(&title, |cand| graph.get_node(cand).is_some());
        let task = Task {
            id,
            title,
            description: Some(format!(
                "Applied directly via the fast lane from a {} chat request.",
                origin.channel.label(),
            )),
            status: Status::Done,
            completion_contract: CompletionContract::Report,
            created_at: Some(now.clone()),
            completed_at: Some(now.clone()),
            last_interaction_at: Some(now),
            tags: vec!["fast-lane".to_string()],
            ..Default::default()
        }
        .with_family_origin(origin);
        graph.add_node(Node::Task(task));
        Ok(())
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const W29: &str = include_str!("../../tests/fixtures/family_plan_w29.md");

    fn today() -> NaiveDate {
        // A Tuesday inside the W29 plan week (2026-07-14).
        NaiveDate::from_ymd_opt(2026, 7, 14).unwrap()
    }

    fn fast(msg: &str) -> FastLaneOp {
        match classify(msg, today()) {
            Classification::FastLane(op) => op,
            other => panic!("expected fast lane for {msg:?}, got {other:?}"),
        }
    }

    fn fallback(msg: &str) -> FallbackReason {
        match classify(msg, today()) {
            Classification::Fallback(r) => r,
            other => panic!("expected fallback for {msg:?}, got {other:?}"),
        }
    }

    // ---- a question is never a change ---------------------------------------

    /// What a family asks about a meal, as it is typed on a phone. Each is tried bare,
    /// with a word in front and with its mark. The website has the same table
    /// (claw3d-bridge/test/mealDecision.test.mjs).
    const ASKS_NOT_TELLS: &[&str] = &[
        "do we have pizza on Friday",
        "what do we have for dinner on Friday",
        "what did we have for dinner on Monday",
        "did we have pasta on Monday",
        "should we have pasta on Friday",
        "is Friday still pizza",
        "are we having pizza on Friday",
        "does Friday have a dinner",
        "which dinner do we have on Tuesday",
        "why do we have pizza on Friday",
        "did we swap Friday to tacos",
        "what did we change Friday to",
        "should I make pasta on Friday",
        "how about we have pizza on Friday",
        "do you know what we have on Friday",
        "can you tell me what we have on Friday",
        "tell me what we have on Friday",
        "I wonder what we have on Friday",
        "not sure what we have for dinner on Friday",
        "is there a plan to have pizza on Friday",
        "can we still have pizza on Friday",
        "may I have pizza on Friday",
        "we have pizza on Friday",
        "we still have pizza on Friday",
        "don't set Friday's dinner to carbonara",
        "don\u{2019}t swap Friday to tacos",
        "never make Friday tacos",
        "swap Friday to tacos if the kids agree",
    ];

    /// What changes a meal, and is applied at once.
    const TELLS: &[(&str, &str)] = &[
        ("swap Friday to tacos", "meal-swap"),
        ("make Friday tacos", "meal-swap"),
        ("change Friday's dinner to homemade pizza", "meal-swap"),
        ("set Friday's dinner to carbonara", "meal-swap"),
        ("can we do pasta Thursday", "meal-swap"),
        ("could we have tacos on Friday", "meal-swap"),
        ("can you please make friday tacos", "meal-swap"),
        ("let's have tacos for dinner on Tuesday", "meal-swap"),
        ("let's do pizza on Friday", "meal-swap"),
        ("we have to change Friday to tacos", "meal-swap"),
        // The line calls it the dinner, so it is one, known to the house or not.
        ("set Friday's dinner to osso buco", "meal-swap"),
        ("change Thursday's dinner to fish and chips", "meal-swap"),
        ("set tonight's dinner to leftovers", "meal-swap"),
        ("change dinner on Friday to eating out", "meal-swap"),
        ("add garlic bread to Monday's dinner", "meal-add"),
        ("add roast mushrooms on Tuesday", "meal-add"),
        ("add a broccoli side to Monday", "meal-add"),
        ("drop Monday's side salad", "meal-remove"),
        ("remove Friday's dessert", "meal-remove"),
    ];

    const WORDS_IN_FRONT: &[&str] = &["", "hey ", "so ", "ok ", "and ", "sorry ", "ok so "];

    fn lane_of(msg: &str) -> String {
        match classify(msg, today()) {
            Classification::FastLane(op) => op.kind_label().to_string(),
            Classification::Ask { .. } => "ask".to_string(),
            Classification::Fallback(_) => "none".to_string(),
        }
    }

    #[test]
    fn a_question_is_never_a_meal_edit() {
        let mut tried = 0;
        for ask in ASKS_NOT_TELLS {
            for front in WORDS_IN_FRONT {
                for mark in ["", "?"] {
                    let line = format!("{front}{ask}{mark}");
                    assert!(
                        asks_rather_than_tells(&line),
                        "{line:?} asks, denies or reports: it does not tell"
                    );
                    let lane = lane_of(&line);
                    assert!(
                        !lane.starts_with("meal-"),
                        "{line:?} must not be applied as a change to a meal, got {lane}"
                    );
                    tried += 1;
                }
            }
        }
        assert_eq!(tried, ASKS_NOT_TELLS.len() * WORDS_IN_FRONT.len() * 2);
    }

    #[test]
    fn what_tells_is_still_applied_at_once() {
        for (tell, lane) in TELLS {
            for front in ["", "hey ", "ok ", "please "] {
                let line = format!("{front}{tell}");
                assert!(
                    !asks_rather_than_tells(&line),
                    "{line:?} tells the house to change a meal"
                );
                assert_eq!(&lane_of(&line), lane, "{line:?}");
            }
        }
    }

    /// The guard is in front of the MEAL matchers only. A shopping line carries question
    /// words and "not" as a matter of course and has its own lane.
    #[test]
    fn the_question_guard_leaves_shopping_alone() {
        assert_eq!(lane_of("add milk to the shopping list"), "shopping-add");
        assert_eq!(
            lane_of("we do not need milk, take it off the shopping list"),
            lane_of("take milk off the shopping list"),
            "a denial in a shopping line is the shopping lane's to read"
        );
    }

    /// What names a day and a thing to change it to, and is no dinner.
    const NOT_A_DINNER: &[&str] = &[
        "change Friday's workout to yoga",
        "change Friday's run to a swim",
        "swap Friday's yoga for pilates",
        "make Friday a rest day",
        "change Saturday's lunch to soup",
        "let's have tacos for lunch on Tuesday",
        "make Sunday breakfast pancakes",
        "move the meeting to Friday",
        "add a snack on Tuesday",
    ];

    #[test]
    fn only_a_dinner_is_changed_as_a_dinner() {
        for line in NOT_A_DINNER {
            for front in ["", "hey ", "ok ", "please "] {
                let line = format!("{front}{line}");
                assert!(not_about_a_dinner(&line), "{line:?} is not about a dinner");
                let lane = lane_of(&line);
                assert!(
                    !lane.starts_with("meal-"),
                    "{line:?} must not be applied as a change to a dinner, got {lane}"
                );
                assert!(!changes_a_meal(&line), "{line:?}");
            }
        }
        // The control: what tells the house to change a dinner is about one.
        for (tell, _) in TELLS {
            assert!(!not_about_a_dinner(tell), "{tell:?} is about a dinner");
            assert!(changes_a_meal(tell), "{tell:?} changes a meal");
        }
        // A question changes nothing, so it is nobody's change to confirm.
        assert!(!changes_a_meal("do we have pizza on Friday"));
        assert!(!changes_a_meal("add milk to the shopping list"));
        assert!(!changes_a_meal("remind me to make tacos on Friday"));
    }

    /// What has the shape of a change to a dinner and may be none: a helper gets these. The
    /// last ones are food; whoever gets the line knows that.
    const NOT_SURE: &[&str] = &[
        "do the laundry on saturday",
        "we are going to the lake on saturday",
        "have grandma over on sunday",
        "have the dentist on tuesday",
        "have coffee with Anna on saturday",
        "we have to wrap the presents on saturday",
        "move the swimming lesson to Saturday morning",
        "add a dentist visit on tuesday",
        "add dinner with the neighbours on saturday",
        // Food is named, and what they say is something else.
        "make sure to defrost the chicken on thursday",
        "have squash with tom on thursday",
        "do the chicken coop on saturday",
        "make turkey sandwiches for the school trip on friday",
        "have sam's pizza money ready on friday",
        "make friday less beef",
        "change friday's dinner for sam, he is allergic to salmon",
        // Still to be found, or with a time in it.
        "change friday's dinner to something without pork",
        "set friday's dinner to anything but chicken",
        "set friday's dinner to tacos at 7 and bath at 8",
        "change friday's dinner to 7pm",
        "make Friday osso buco",
        "add a dessert on Tuesday",
        "add a side salad to Monday",
    ];

    #[test]
    fn only_what_is_surely_a_dinner_is_written_as_one() {
        for line in NOT_SURE {
            for front in ["", "hey ", "ok ", "please "] {
                let line = format!("{front}{line}");
                assert_eq!(lane_of(&line), "none", "{line:?}");
                assert!(!changes_a_meal(&line), "{line:?}");
            }
        }
    }

    /// What names two days: an exchange, a copy, a move.
    const NAMES_TWO_DAYS: &[&str] = &[
        "swap Friday and Saturday",
        "swap Friday with Saturday",
        "switch Friday and Saturday",
        "swap Friday's dinner with Saturday's",
        "make Friday the same as Saturday",
        "change Friday to Saturday's dinner",
        "swap Monday for Tuesday",
        "can we swap fri and sat",
        "move it from Thursday to Friday",
        "swap tonight and tomorrow",
        "set Friday's dinner to Sunday roast",
    ];

    #[test]
    fn one_dinner_at_a_time() {
        for line in NAMES_TWO_DAYS {
            for front in ["", "hey ", "ok ", "please "] {
                let line = format!("{front}{line}");
                assert!(names_two_days(&line), "{line:?} names two days");
                let lane = lane_of(&line);
                assert!(
                    !lane.starts_with("meal-"),
                    "{line:?} must not be applied as a change to one dinner, got {lane}"
                );
                assert!(!changes_a_meal(&line), "{line:?}");
            }
        }
        // The control: what tells the house to change a dinner names one day — also when
        // it says the day twice, and when the dish has "sun" in it.
        for (tell, _) in TELLS {
            assert!(!names_two_days(tell), "{tell:?} names one day");
        }
        for tell in [
            "make Friday sun-dried tomato pasta",
            "make Tuesday taco tuesday",
            "change tonight's dinner to tacos",
            "on Fridays we do pizza, so make Friday pizza",
        ] {
            assert!(!names_two_days(tell), "{tell:?} names one day");
        }
        let sun_dried = "set Friday's dinner to sun-dried tomato pasta";
        assert_eq!(lane_of(sun_dried), "meal-swap");
    }

    /// The real write, on the plan fixture: the released rule answered "Done — we have
    /// pizza Friday" and wrote it. Now the plan is byte for byte what it was.
    #[test]
    fn a_question_leaves_the_plan_as_it_was() {
        let dir = std::env::temp_dir().join(format!("fastlane-asks-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        let plans = dir.join("plans");
        std::fs::create_dir_all(&plans).unwrap();
        let plan_path = plans.join("2026-W29-family-plan.md");
        std::fs::write(&plan_path, W29).unwrap();

        for line in [
            "hey do we have pizza on Friday?",
            "do we have pizza on Friday",
            "so what do we have for dinner on Friday",
            "tell me what we have on Friday",
            "don't swap Friday to tacos",
        ] {
            match run_fast_lane(&dir, line, today()) {
                FastLaneResult::Fallback { .. } => {}
                other => panic!("{line:?} is for a helper to answer, got {other:?}"),
            }
            assert_eq!(
                std::fs::read_to_string(&plan_path).unwrap(),
                W29,
                "{line:?} must leave the plan as it was"
            );
        }
        // The control: the same seam does write when it is told to.
        match run_fast_lane(&dir, "swap Friday to tacos", today()) {
            FastLaneResult::Applied { .. } => {}
            other => panic!("expected the swap to apply, got {other:?}"),
        }
        assert_ne!(std::fs::read_to_string(&plan_path).unwrap(), W29);
        std::fs::remove_dir_all(&dir).ok();
    }

    fn with_meals_heading(replacement: &str) -> String {
        W29.lines()
            .map(|line| {
                if line
                    .strip_prefix("## ")
                    .map(family_plan::is_meals_section_heading)
                    .unwrap_or(false)
                {
                    replacement
                } else {
                    line
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    // ---- classification: each fast-lane op -------------------------------

    #[test]
    fn fast_lane_classifies_meal_swap() {
        assert_eq!(
            fast("swap Friday to tacos"),
            FastLaneOp::MealSwap {
                day: Weekday::Fri,
                dish: "tacos".into()
            }
        );
        assert_eq!(
            fast("change Friday's dinner to homemade pizza"),
            FastLaneOp::MealSwap {
                day: Weekday::Fri,
                dish: "homemade pizza".into()
            }
        );
        assert_eq!(
            fast("make Friday tacos"),
            FastLaneOp::MealSwap {
                day: Weekday::Fri,
                dish: "tacos".into()
            }
        );
    }

    #[test]
    fn fast_lane_classifies_meal_add() {
        assert_eq!(
            fast("add roast mushrooms on Tuesday"),
            FastLaneOp::MealAdd {
                day: Weekday::Tue,
                addition: "roast mushrooms".into()
            }
        );
        assert_eq!(
            fast("add a broccoli side to Monday"),
            FastLaneOp::MealAdd {
                day: Weekday::Mon,
                addition: "broccoli side".into()
            }
        );
    }

    #[test]
    fn fast_lane_classifies_meal_remove() {
        assert_eq!(
            fast("drop the side salad on Monday"),
            FastLaneOp::MealRemove {
                day: Weekday::Mon,
                target: "side salad".into()
            }
        );
        assert_eq!(
            fast("remove Friday's dessert"),
            FastLaneOp::MealRemove {
                day: Weekday::Fri,
                target: "dessert".into()
            }
        );
    }

    #[test]
    fn fast_lane_classifies_shopping_add() {
        assert_eq!(
            fast("add milk to the shopping list"),
            FastLaneOp::ShoppingAdd {
                item: "milk".into()
            }
        );
        assert_eq!(
            fast("put eggs on the list"),
            FastLaneOp::ShoppingAdd {
                item: "eggs".into()
            }
        );
        assert_eq!(
            fast("we need bananas on the shopping list"),
            FastLaneOp::ShoppingAdd {
                item: "bananas".into()
            }
        );
    }

    // ---- reminders ---------------------------------------------------------

    #[test]
    fn what_is_about_a_reminder_changes_neither_the_plan_nor_the_list() {
        let (root, plan) = house_with_an_old_plan();
        for said in [
            "remind me to defrost the chicken when I get home on Friday",
            "remind me to add milk to the shopping list on Friday",
            "remind me to swap Friday to tacos",
            "set a reminder for Friday: pizza",
            "cancel Friday's reminder about the pizza",
            "remind me what was in Monday's risotto",
            "don't forget to remind me about the dentist",
        ] {
            assert_eq!(fallback(said), FallbackReason::Reminder, "{said:?}");
            let done = run_fast_lane(root.path(), said, today());
            assert!(matches!(done, FastLaneResult::Fallback { .. }), "{done:?}");
        }
        assert_eq!(std::fs::read_to_string(plan).unwrap(), W29);
        assert!(!root.path().join(".casa/shopping").exists());
    }

    // ---- "forget" --------------------------------------------------------

    #[test]
    fn what_is_not_to_be_forgotten_does_not_come_off_the_list() {
        for said in [
            "don't forget the eggs",
            "don't forget the eggs on the shopping list",
            "forget the eggs",
        ] {
            assert_eq!(fallback(said), FallbackReason::NotASimpleEdit, "{said:?}");
        }
        assert_eq!(
            fast("don't forget to add milk to the shopping list"),
            FastLaneOp::ShoppingAdd {
                item: "milk".into()
            }
        );
    }

    // ---- fallback classification -----------------------------------------

    #[test]
    fn fast_lane_falls_back_on_open_ended_ask() {
        assert_eq!(
            fallback("what's for dinner on Friday?"),
            FallbackReason::NotASimpleEdit
        );
        assert_eq!(
            fallback("rebalance the week around Clara's travel"),
            FallbackReason::Compound
        );
        assert_eq!(
            fallback("can you plan the whole week for me"),
            FallbackReason::Compound
        );
        assert_eq!(fallback("thanks so much!"), FallbackReason::NotASimpleEdit);
    }

    #[test]
    fn fast_lane_mixed_ask_swap_plus_rebalance_falls_back_to_full_pipeline() {
        // The headline mixed-ask case: a clean swap tangled with open-ended work.
        assert_eq!(
            fallback("swap Friday to tacos and rebalance the week"),
            FallbackReason::Compound
        );
    }

    #[test]
    fn fast_lane_mixed_two_edits_falls_back() {
        // Two independent simple edits in one breath is still "compound" — the
        // full pipeline handles the pair rather than half-applying one.
        assert_eq!(
            fallback("swap Friday to tacos and add milk to the shopping list"),
            FallbackReason::Compound
        );
        assert_eq!(
            fallback("change Friday to pizza and Saturday to sushi"),
            FallbackReason::Compound
        );
    }

    // ---- ask → dish transform + semantic sanity gate ---------------------

    #[test]
    fn fast_lane_asks_become_dishes_not_sentences() {
        // Theo's exact sentence (2026-07-14): a raw greeting+request must be
        // transformed into a dish, never applied verbatim as the meal title.
        assert_eq!(
            fast("hey can you swap monday with zucchini and tofu"),
            FastLaneOp::MealSwap {
                day: Weekday::Mon,
                dish: "zucchini and tofu".into()
            }
        );
        // As Theo spelled it nobody can be sure that it is food, and a helper gets it.
        assert_eq!(
            fallback("hey can you swap monday with zuxxhini and tofu"),
            FallbackReason::UnknownDish
        );
        // A polite request husk on a swap is peeled to the dish.
        assert_eq!(
            fast("can you please make friday tacos"),
            FastLaneOp::MealSwap {
                day: Weekday::Fri,
                dish: "tacos".into()
            }
        );
        // A meal add still resolves to a clean component.
        assert_eq!(
            fast("add pasta thursday"),
            FastLaneOp::MealAdd {
                day: Weekday::Thu,
                addition: "pasta".into()
            }
        );
    }

    #[test]
    fn fast_lane_vague_dish_falls_back_to_full_pipeline() {
        // "swap something nice for friday" carries no actual dish — the sanity
        // gate refuses it so the full pipeline can ask what "nice" means.
        assert_eq!(
            fallback("swap something nice for friday"),
            FallbackReason::NotASimpleEdit
        );
        assert_eq!(
            fallback("change monday to something healthy"),
            FallbackReason::NotASimpleEdit
        );
    }

    #[test]
    fn looks_like_dish_gate_rejects_asks_and_accepts_dishes() {
        for dish in [
            "tacos",
            "osso buco",
            "zucchini & tofu stir-fry",
            "eating out",
        ] {
            assert!(looks_like_dish(dish), "{dish:?}");
        }
        for none in [
            "hey can you swap with zuxxhini and tofu",
            "what's for dinner?",
            "something without pork",
            "tacos at 7",
            "",
            "please could you change it to a really long rambling sentence about dinner tonight",
        ] {
            assert!(!looks_like_dish(none), "{none:?}");
        }
    }

    #[test]
    fn ask_to_dish_strips_husk_or_refuses() {
        let dish = ask_to_dish;
        assert_eq!(
            dish("hey can you swap with tacos").as_deref(),
            Some("tacos")
        );
        assert_eq!(dish("please make it pizza").as_deref(), Some("pizza"));
        assert_eq!(dish("something nice for"), None);
        assert_eq!(dish("can you swap it"), None);
    }

    #[test]
    fn fast_lane_shopping_compound_items_stay_single_op() {
        // "milk and eggs" is one shopping add, not a compound ask.
        assert_eq!(
            fast("add milk and eggs to the shopping list"),
            FastLaneOp::ShoppingAdd {
                item: "milk and eggs".into()
            }
        );
    }

    // ---- apply + round-trip against the real parser ----------------------

    #[test]
    fn fast_lane_apply_meal_swap_round_trips() {
        let op = FastLaneOp::MealSwap {
            day: Weekday::Fri,
            dish: "tacos".into(),
        };
        let edited = apply_to_content("2026-W29", W29, &op).expect("swap applies");
        let doc = PlanDoc::parse("2026-W29", &edited);
        let fri = doc.meals.iter().find(|m| m.weekday == "Fri").unwrap();
        assert_eq!(fri.dish, "tacos");
        // Untouched days survive.
        assert!(
            doc.meals
                .iter()
                .any(|m| m.weekday == "Mon" && m.dish.contains("curry"))
        );
        assert_eq!(doc.meals.len(), 7, "no rows lost");
    }

    #[test]
    fn fast_lane_apply_meal_swap_accepts_legacy_meals_heading() {
        let legacy = with_meals_heading("## Meals");
        let op = FastLaneOp::MealSwap {
            day: Weekday::Fri,
            dish: "tacos".into(),
        };
        let edited = apply_to_content("2026-W29", &legacy, &op).expect("legacy swap applies");
        let doc = PlanDoc::parse("2026-W29", &edited);
        assert_eq!(
            doc.meals.iter().find(|m| m.weekday == "Fri").unwrap().dish,
            "tacos"
        );
    }

    #[test]
    fn fast_lane_meal_edit_without_a_meals_heading_is_refused() {
        let no_heading = with_meals_heading("## Supper notes");
        let op = FastLaneOp::MealSwap {
            day: Weekday::Fri,
            dish: "tacos".into(),
        };
        assert_eq!(
            apply_to_content("2026-W29", &no_heading, &op),
            Err(FastLaneError::DayNotFound)
        );
    }

    #[test]
    fn fast_lane_apply_meal_add_round_trips() {
        let op = FastLaneOp::MealAdd {
            day: Weekday::Wed,
            addition: "garlic bread".into(),
        };
        let edited = apply_to_content("2026-W29", W29, &op).expect("add applies");
        let doc = PlanDoc::parse("2026-W29", &edited);
        let wed = doc.meals.iter().find(|m| m.weekday == "Wed").unwrap();
        assert!(wed.dish.contains("garlic bread"));
        assert!(wed.dish.contains("Lentil"), "original dish preserved");
    }

    #[test]
    fn fast_lane_apply_meal_remove_round_trips() {
        // Monday's dish has a "side salad" only after an add; build that first.
        let added = apply_to_content(
            "2026-W29",
            W29,
            &FastLaneOp::MealAdd {
                day: Weekday::Mon,
                addition: "side salad".into(),
            },
        )
        .unwrap();
        let removed = apply_to_content(
            "2026-W29",
            &added,
            &FastLaneOp::MealRemove {
                day: Weekday::Mon,
                target: "side salad".into(),
            },
        )
        .expect("remove applies");
        let doc = PlanDoc::parse("2026-W29", &removed);
        let mon = doc.meals.iter().find(|m| m.weekday == "Mon").unwrap();
        assert!(!mon.dish.to_lowercase().contains("side salad"));
        assert!(mon.dish.contains("curry"), "the main dish stays");
    }

    #[test]
    fn fast_lane_apply_shopping_add_round_trips() {
        let op = FastLaneOp::ShoppingAdd {
            item: "olive oil".into(),
        };
        let edited = apply_to_content("2026-W29", W29, &op).expect("shopping add applies");
        let doc = PlanDoc::parse("2026-W29", &edited);
        assert!(
            doc.shopping
                .iter()
                .flat_map(|s| s.items.iter())
                .any(|i| i.contains("olive oil"))
        );
    }

    #[test]
    fn fast_lane_apply_unknown_day_errors_not_corrupts() {
        // A plan without that weekday row → DayNotFound, never a silent no-op write.
        let plan = "# Plan\n\n**Week of Monday 2026-07-13 → Sunday 2026-07-19**\n\n## 1. Meal plan\n\n| Day | Slot | Dish |\n|---|---|---|\n| Mon 07-13 | Veg | Curry |\n";
        let op = FastLaneOp::MealSwap {
            day: Weekday::Fri,
            dish: "tacos".into(),
        };
        assert_eq!(
            apply_to_content("2026-W29", plan, &op),
            Err(FastLaneError::DayNotFound)
        );
    }

    #[test]
    fn fast_lane_remove_absent_component_errors() {
        let op = FastLaneOp::MealRemove {
            day: Weekday::Fri,
            target: "pineapple".into(),
        };
        let err = apply_to_content("2026-W29", W29, &op).unwrap_err();
        assert!(matches!(err, FastLaneError::NotApplicable(_)));
    }

    // ---- report-back lines -----------------------------------------------

    #[test]
    fn fast_lane_report_lines_are_plain_voice() {
        assert_eq!(
            report_line(&FastLaneOp::MealSwap {
                day: Weekday::Fri,
                dish: "tacos".into()
            }),
            "Done — tacos Friday 🌮"
        );
        assert_eq!(
            report_line(&FastLaneOp::ShoppingAdd {
                item: "milk".into()
            }),
            "Done — milk on the shopping list 🛒"
        );
        assert_eq!(
            report_line(&FastLaneOp::MealRemove {
                day: Weekday::Mon,
                target: "side salad".into()
            }),
            "Done — dropped side salad from Monday ✂️"
        );
    }

    // ---- live-cert shopping mutation language (task engine-shopping-language) ----
    // Every phrase below is VERBATIM from docs/reviews/LIVE-CONVO-CERT-2026-07-26.md
    // (C056–C064), including the corpus's mangled "Don not". Measured on this engine
    // before the fix: the removals reached nothing, "glorptwax" was WRITTEN and
    // confirmed, the held ask was WRITTEN, and the out-of sentence was unrecognized.

    fn ask_reason(msg: &str) -> AskReason {
        match classify(msg, today()) {
            Classification::Ask { reason, .. } => reason,
            other => panic!("expected an ASK for {msg:?}, got {other:?}"),
        }
    }

    #[test]
    fn c056_c057_removal_phrasings_reach_a_real_removal_op() {
        assert_eq!(
            fast("Remove AA batteries again."),
            FastLaneOp::ShoppingRemove {
                item: "aa batteries".into()
            }
        );
        assert_eq!(
            fast("Take dishwasher tablets back off."),
            FastLaneOp::ShoppingRemove {
                item: "dishwasher tablets".into()
            }
        );
        assert_eq!(
            fast("remove the AA batteries from the shopping list"),
            FastLaneOp::ShoppingRemove {
                item: "aa batteries".into()
            }
        );
        assert_eq!(
            fast("scratch the olive oil off the shopping list"),
            FastLaneOp::ShoppingRemove {
                item: "olive oil".into()
            }
        );
    }

    #[test]
    fn c058_a_nonsense_item_is_asked_about_never_written() {
        for phrase in [
            "Add glorptwax to shopping.",
            "Add glorptwax to the shopping list.",
        ] {
            assert_eq!(ask_reason(phrase), AskReason::UnknownItem);
            // And emphatically NOT a write.
            assert!(
                !matches!(
                    classify(phrase, today()),
                    Classification::FastLane(FastLaneOp::ShoppingAdd { .. })
                ),
                "{phrase:?} must never classify as a shopping ADD"
            );
        }
        // A real good the aisle taxonomy has no entry for still lands normally.
        assert_eq!(
            fast("add freezer bags to the shopping list"),
            FastLaneOp::ShoppingAdd {
                item: "freezer bags".into()
            }
        );
    }

    #[test]
    fn c059_a_held_ask_asks_and_never_writes() {
        // The corpus phrase verbatim, "Don not" and all.
        assert_eq!(
            ask_reason("We are low on baking soda. Don not add it yet—ask me first."),
            AskReason::HeldAsk
        );
        assert_eq!(
            ask_reason("Don't add olive oil to the shopping list yet—ask me first."),
            AskReason::HeldAsk
        );
        assert_eq!(
            ask_reason("We're low on baking soda. Don't add it to the list yet—ask me first."),
            AskReason::HeldAsk
        );
    }

    #[test]
    fn c060_a_cancel_takes_the_item_back_off() {
        assert_eq!(
            fast("no baking soda needed after all"),
            FastLaneOp::ShoppingRemove {
                item: "baking soda".into()
            }
        );
        assert_eq!(
            fast("we don't need the batteries anymore"),
            FastLaneOp::ShoppingRemove {
                item: "batteries".into()
            }
        );
    }

    #[test]
    fn c064_the_out_of_sentence_yields_exactly_one_item() {
        // The misparse the report caught: one SENTENCE, one item — never the
        // duplicated literal "olive oil—add olive oil".
        assert_eq!(
            fast("We are out of olive oil—add olive oil."),
            FastLaneOp::ShoppingAdd {
                item: "olive oil".into()
            }
        );
        assert_eq!(
            fast("We are out of olive oil—add olive oil to the shopping list."),
            FastLaneOp::ShoppingAdd {
                item: "olive oil".into()
            }
        );
    }

    #[test]
    fn crossing_an_item_off_is_never_a_removal_op() {
        // Bought ≠ deleted: the row stays, struck through. Never a fast-lane write.
        assert_eq!(
            fallback("cross the milk off the list"),
            FallbackReason::NotASimpleEdit
        );
        assert_eq!(
            fallback("checked off the eggs on the shopping list"),
            FallbackReason::NotASimpleEdit
        );
    }

    #[test]
    fn a_meal_edit_is_not_hijacked_by_the_shopping_lane() {
        // The shopping lane shares the "add"/"remove" verbs with the meal ops. A turn
        // that names a day and no list is still a MENU change.
        assert_eq!(
            fast("drop Monday's side salad"),
            FastLaneOp::MealRemove {
                day: Weekday::Mon,
                target: "side salad".into()
            }
        );
        assert_eq!(
            fast("add roast mushrooms on Tuesday"),
            FastLaneOp::MealAdd {
                day: Weekday::Tue,
                addition: "roast mushrooms".into()
            }
        );
        assert_eq!(
            fast("swap Friday to tacos"),
            FastLaneOp::MealSwap {
                day: Weekday::Fri,
                dish: "tacos".into()
            }
        );
        // An unscoped dish word is plan-OR-list: left to the composer, not applied.
        assert_eq!(fallback("remove the pasta"), FallbackReason::NotASimpleEdit);
    }

    #[test]
    fn an_action_sentence_is_never_a_silent_list_write() {
        // Found by probing the finished lane through `wg telegram shopping`
        // (task shopping-engine-half). Each of these named NO list, yet each wrote a
        // junk row and confirmed it: "chicken in the oven", "to talk about the milk",
        // "to get milk", "bottle of wine on the way home". An unscoped turn that is
        // about DOING something belongs to the composer.
        for phrase in [
            "put the chicken in the oven",
            "we need to talk about the milk",
            "grab a bottle of wine on the way home",
            "we need to buy a gift for the party",
        ] {
            assert_eq!(
                classify(phrase, today()),
                Classification::Fallback(FallbackReason::NotASimpleEdit),
                "{phrase:?} must reach the composer, not the shopping list"
            );
        }
        // The real buy asks still land, and the verb never survives into the row.
        assert_eq!(
            fast("we need to get milk"),
            FastLaneOp::ShoppingAdd {
                item: "milk".into()
            }
        );
        assert_eq!(
            fast("add a gift for the party to the shopping list"),
            FastLaneOp::ShoppingAdd {
                item: "gift for the party".into()
            }
        );
    }

    #[test]
    fn apply_shopping_remove_really_removes_and_round_trips() {
        let op = FastLaneOp::ShoppingRemove {
            item: "spinach".into(),
        };
        let before = PlanDoc::parse("2026-W29", W29);
        assert!(
            before
                .shopping
                .iter()
                .flat_map(|s| s.items.iter())
                .any(|i| i.to_lowercase().contains("spinach")),
            "fixture precondition: spinach is on the list"
        );
        let edited = apply_to_content("2026-W29", W29, &op).expect("removal applies");
        let after = PlanDoc::parse("2026-W29", &edited);
        assert!(
            !after
                .shopping
                .iter()
                .flat_map(|s| s.items.iter())
                .any(|i| i.to_lowercase().contains("spinach")),
            "the row is gone after the real parser re-reads the file"
        );
        // Exactly ONE row came off — a plural noun cannot empty a section.
        let before_count: usize = before.shopping.iter().map(|s| s.items.len()).sum();
        let after_count: usize = after.shopping.iter().map(|s| s.items.len()).sum();
        assert_eq!(after_count, before_count - 1);
    }

    #[test]
    fn apply_shopping_remove_of_an_absent_item_is_refused() {
        let op = FastLaneOp::ShoppingRemove {
            item: "glorptwax".into(),
        };
        let err = apply_to_content("2026-W29", W29, &op).expect_err("nothing to remove");
        assert!(
            matches!(err, FastLaneError::NotApplicable(_)),
            "got {err:?}"
        );
    }

    #[test]
    fn e2e_a_nonsense_item_and_a_held_ask_leave_the_plan_byte_identical() {
        let dir = std::env::temp_dir().join(format!("fastlane-shop-ask-{}", std::process::id()));
        let plans = dir.join("plans");
        std::fs::create_dir_all(&plans).unwrap();
        let plan_path = plans.join("2026-W29-family-plan.md");
        std::fs::write(&plan_path, W29).unwrap();

        for (phrase, want_lane) in [
            ("Add glorptwax to the shopping list.", "unknown-item"),
            (
                "Don't add olive oil to the shopping list yet—ask me first.",
                "held-ask",
            ),
            // A removal that matches no row is answered honestly, not "done".
            (
                "remove the pineapple from the shopping list",
                "nothing-to-remove",
            ),
        ] {
            match run_fast_lane(&dir, phrase, today()) {
                FastLaneResult::Answered { reply, lane } => {
                    assert_eq!(lane, want_lane, "lane for {phrase:?}");
                    assert!(!reply.is_empty());
                    // The answer must not claim a write.
                    let low = reply.to_lowercase();
                    assert!(
                        !low.starts_with("done"),
                        "an ask must never open like an applied edit: {reply:?}"
                    );
                }
                other => panic!("expected Answered for {phrase:?}, got {other:?}"),
            }
            assert_eq!(
                std::fs::read_to_string(&plan_path).unwrap(),
                W29,
                "the plan file must be untouched after {phrase:?}"
            );
        }

        std::fs::remove_dir_all(&dir).ok();
    }

    /// The family's round-trip: say it, then change your mind.
    ///
    /// This test used to assert the item landed in the PLAN MARKDOWN and that the removal took it back
    /// out of the markdown — which encoded KNOWN-GAPS #7 as if it were the contract. It WAS the bug:
    /// the plan's `## 4.` is DERIVED and regenerated, so an item written there is erased by the next
    /// rewrite, while the same item added on the kiosk (which writes the overlay) survives.
    ///
    /// The assertions are inverted to witness the DURABLE store, and a regeneration step is added
    /// because presence alone cannot tell the two stores apart — both render. A rewrite can.
    #[test]
    fn e2e_a_conversational_shopping_round_trip_lives_in_the_overlay() {
        let dir = std::env::temp_dir().join(format!("fastlane-shop-rt-{}", std::process::id()));
        let plans = dir.join("plans");
        std::fs::create_dir_all(&plans).unwrap();
        let plan_path = plans.join("2026-W29-family-plan.md");
        std::fs::write(&plan_path, W29).unwrap();
        let before = std::fs::read_to_string(&plan_path).unwrap();

        // Put a jotted item on the list the conversational way…
        match run_fast_lane(&dir, "add AA batteries to the shopping list", today()) {
            FastLaneResult::Applied { report, .. } => {
                assert!(report.contains("shopping list"), "got {report:?}")
            }
            other => panic!("expected the add to apply, got {other:?}"),
        }

        // 1. The item is in the DURABLE store…
        let overlay = dir.join(".casa/shopping/2026-W29.json");
        let v: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&overlay).expect("the overlay was written"),
        )
        .unwrap();
        assert_eq!(v["added"][0]["text"], "aa batteries");
        assert_eq!(v["added"][0]["key"], "add:1");
        // …and the family's delta did NOT rewrite the generated plan.
        assert_eq!(
            std::fs::read_to_string(&plan_path).unwrap(),
            before,
            "a family delta must not rewrite the generated plan"
        );

        // 2. THE DISCRIMINATOR. Regenerate the plan the way a rewrite does — the item must SURVIVE.
        //    This is the step an "it appears in the file" assertion cannot perform, and the reason
        //    the original bug shipped green.
        std::fs::write(&plan_path, W29).unwrap();
        let still: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&overlay).unwrap()).unwrap();
        assert_eq!(
            still["added"][0]["text"], "aa batteries",
            "the item must survive a plan regeneration"
        );

        // 3. …then take it back off with the report's own phrasing. THIS was the asymmetry the
        //    live-cert found. Both directions must reach the same store, or the house confirms an
        //    add it cannot undo.
        match run_fast_lane(&dir, "Remove AA batteries again.", today()) {
            FastLaneResult::Applied { report, op, .. } => {
                assert!(matches!(op, FastLaneOp::ShoppingRemove { .. }));
                assert!(report.contains("off the shopping list"), "got {report:?}");
            }
            other => panic!("expected the removal to apply, got {other:?}"),
        }
        let after: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&overlay).unwrap()).unwrap();
        assert_eq!(
            after["added"].as_array().unwrap().len(),
            0,
            "the removal must reach the durable store"
        );
        // The generated plan is untouched by either direction.
        assert_eq!(std::fs::read_to_string(&plan_path).unwrap(), before);

        std::fs::remove_dir_all(&dir).ok();
    }

    /// A removal that names a GENERATED plan row still edits the plan: the two stores do not
    /// overlap, and `remove_item` returning `None` is what distinguishes that case. Without this,
    /// `remove_item` answering `Ok(None)` for a generated row could be read as "the row is gone".
    #[test]
    fn a_removal_of_a_generated_row_still_reaches_the_plan() {
        let dir = std::env::temp_dir().join(format!("fastlane-shop-gen-{}", std::process::id()));
        let plans = dir.join("plans");
        std::fs::create_dir_all(&plans).unwrap();
        let plan_path = plans.join("2026-W29-family-plan.md");
        std::fs::write(&plan_path, W29).unwrap();

        // "Lemons ×3, oranges ×2 (vit-C for iron absorption)" is a GENERATED plan row that occurs
        // exactly ONCE in the whole document, so the classifier resolves it unambiguously and this
        // test can actually exercise the fall-through. ("walnuts" appears 5× across §4 and the §7
        // recipe methods, so the classifier answers `which-item` before any store is consulted — its
        // own correct behaviour, but it would prove nothing about this seam.)
        match run_fast_lane(&dir, "remove lemons from the shopping list", today()) {
            FastLaneResult::Applied { report, op, .. } => {
                assert!(matches!(op, FastLaneOp::ShoppingRemove { .. }));
                assert!(report.contains("off the shopping list"), "got {report:?}");
            }
            other => panic!("expected the plan path to take it off, got {other:?}"),
        }
        let after = std::fs::read_to_string(&plan_path).unwrap();
        assert!(
            !after.to_lowercase().contains("lemons"),
            "the generated row left the plan"
        );
        // The plan WAS rewritten (that is the generated-row path), but no family delta was invented
        // along the way: the two stores do not overlap, and the overlay must stay absent.
        assert!(
            !dir.join(".casa/shopping").exists(),
            "a generated row is not a family delta"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- side-channel files are never the edit target (task sidecar-is-not) ----
    //
    // The read hazard `sidecar-is-not` was opened for has a WRITE twin here: this
    // lane picks a file and rewrites it. Before the shared candidacy gate, any
    // `plans/<week>-*.md` was a target — so a meal swap could land inside a review
    // or a parked `-dinner-suggestions` note, round-trip cleanly there, and be
    // reported to the family as applied while the plan of record never moved.

    /// A file that is plan-SHAPED (real dinners table, real week header) but is not
    /// a plan of record. Content cannot save us here — only the name can.
    fn plan_shaped_impostor() -> String {
        W29.to_string()
    }

    #[test]
    fn the_fast_lane_never_edits_a_review_or_a_parked_note() {
        for name in [
            "2026-W29-nora-review.md",
            "2026-W29-dinner-suggestions.md",
            "2026-W29-family-plan.draft.md",
            "2026-W29-otto-notes.md",
        ] {
            let dir = std::env::temp_dir().join(format!(
                "fastlane-sidecar-{}-{}",
                std::process::id(),
                name.replace('.', "_")
            ));
            std::fs::remove_dir_all(&dir).ok();
            let plans = dir.join("plans");
            std::fs::create_dir_all(&plans).unwrap();
            let path = plans.join(name);
            let before = plan_shaped_impostor();
            std::fs::write(&path, &before).unwrap();

            // No plan of record exists, so the honest outcome is a fallback to the
            // full pipeline — never a confident edit of the impostor.
            let result = run_fast_lane(&dir, "swap Friday to tacos", today());
            assert!(
                matches!(result, FastLaneResult::Fallback { .. }),
                "{name}: expected a fallback, got {result:?}"
            );
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                before,
                "{name}: the file must be byte-identical — the lane never wrote here"
            );
            std::fs::remove_dir_all(&dir).ok();
        }
    }

    #[test]
    fn the_fast_lane_edits_the_family_plan_beside_a_sidecar() {
        let dir =
            std::env::temp_dir().join(format!("fastlane-sidecar-pick-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        let plans = dir.join("plans");
        std::fs::create_dir_all(&plans).unwrap();
        let plan_path = plans.join("2026-W29-family-plan.md");
        let note_path = plans.join("2026-W29-dinner-suggestions.md");
        std::fs::write(&plan_path, W29).unwrap();
        let note = plan_shaped_impostor();
        std::fs::write(&note_path, &note).unwrap();

        match run_fast_lane(&dir, "swap Friday to tacos", today()) {
            FastLaneResult::Applied { week_code, .. } => assert_eq!(week_code, "2026-W29"),
            other => panic!("expected the swap to apply, got {other:?}"),
        }
        assert!(
            std::fs::read_to_string(&plan_path)
                .unwrap()
                .to_lowercase()
                .contains("tacos"),
            "the edit landed in the plan of record"
        );
        assert_eq!(
            std::fs::read_to_string(&note_path).unwrap(),
            note,
            "and the parked note was not touched"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    // ---- end-to-end orchestrator against a temp plan dir -----------------

    #[test]
    fn fast_lane_run_end_to_end_applies_and_reports() {
        let dir = std::env::temp_dir().join(format!("fastlane-e2e-{}", std::process::id()));
        let plans = dir.join("plans");
        std::fs::create_dir_all(&plans).unwrap();
        let plan_path = plans.join("2026-W29-family-plan.md");
        std::fs::write(&plan_path, W29).unwrap();

        let result = run_fast_lane(&dir, "swap Friday to tacos", today());
        match &result {
            FastLaneResult::Applied {
                report,
                op,
                week_code,
            } => {
                assert_eq!(report, "Done — tacos Friday 🌮");
                assert_eq!(week_code, "2026-W29");
                assert!(matches!(op, FastLaneOp::MealSwap { .. }));
            }
            other => panic!("expected Applied, got {other:?}"),
        }
        // The file on disk actually changed and still parses.
        let after = std::fs::read_to_string(&plan_path).unwrap();
        let doc = PlanDoc::parse("2026-W29", &after);
        assert_eq!(
            doc.meals.iter().find(|m| m.weekday == "Fri").unwrap().dish,
            "tacos"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn fast_lane_run_falls_back_when_not_simple() {
        let dir = std::env::temp_dir().join(format!("fastlane-fb-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("plans")).unwrap();
        std::fs::write(dir.join("plans/2026-W29-family-plan.md"), W29).unwrap();

        let result = run_fast_lane(&dir, "swap Friday to tacos and rebalance the week", today());
        assert!(matches!(result, FastLaneResult::Fallback { .. }));
        // The plan on disk is untouched by a fallback.
        let after = std::fs::read_to_string(dir.join("plans/2026-W29-family-plan.md")).unwrap();
        assert!(after.contains("beef & vegetable stir-fry"));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn fast_lane_run_falls_back_with_no_plan_dir() {
        let dir = std::env::temp_dir().join(format!("fastlane-noplan-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let result = run_fast_lane(&dir, "swap Friday to tacos", today());
        assert!(matches!(result, FastLaneResult::Fallback { .. }));
        std::fs::remove_dir_all(&dir).ok();
    }

    // ---- a plan speaks only for its own week ------------------------------

    /// A house whose only plan is for the week of July 13 (W29).
    fn house_with_an_old_plan() -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let plan = root.path().join("plans/2026-W29-family-plan.md");
        std::fs::create_dir_all(plan.parent().unwrap()).unwrap();
        std::fs::write(&plan, W29).unwrap();
        (root, plan)
    }

    fn jotted(root: &Path, week: &str) -> Vec<String> {
        let list = shopping_overlay::overlay_path(root, week);
        let list = std::fs::read_to_string(list).unwrap_or("{}".into());
        let list: serde_json::Value = serde_json::from_str(&list).unwrap();
        let items = list["added"].as_array().cloned().unwrap_or_default();
        let text = |item: serde_json::Value| item["text"].as_str().unwrap().to_string();
        items.into_iter().map(text).collect()
    }

    #[test]
    fn in_a_week_without_a_plan_the_last_one_stays_as_it_is() {
        let (root, plan) = house_with_an_old_plan();
        for ask in ["swap Friday to tacos", "make friday dinner tacos"] {
            let result = run_fast_lane(root.path(), ask, on(2026, 8, 5));
            assert!(
                matches!(result, FastLaneResult::Fallback { .. }),
                "{result:?}"
            );
        }
        let list = "add lemons to the shopping list";
        match run_fast_lane(root.path(), list, on(2026, 8, 5)) {
            FastLaneResult::Applied { week_code, .. } => assert_eq!(week_code, "2026-W32"),
            other => panic!("{other:?}"),
        }
        assert_eq!(jotted(root.path(), "2026-W32"), ["lemons"]);
        assert!(jotted(root.path(), "2026-W29").is_empty());
        assert_eq!(std::fs::read_to_string(plan).unwrap(), W29);
    }

    #[test]
    fn a_dinner_of_next_week_is_not_the_one_they_just_had() {
        // Saturday July 18: there is no plan for Monday the 20th yet.
        let (root, plan) = house_with_an_old_plan();
        let ask = "swap Monday to tacos";
        let result = run_fast_lane(root.path(), ask, on(2026, 7, 18));
        assert!(
            matches!(result, FastLaneResult::Fallback { .. }),
            "{result:?}"
        );
        assert_eq!(std::fs::read_to_string(&plan).unwrap(), W29);

        let next = plan.with_file_name("2026-W30-family-plan.md");
        std::fs::write(&next, a_week_later(W29)).unwrap();
        match run_fast_lane(root.path(), ask, on(2026, 7, 18)) {
            FastLaneResult::Applied { week_code, .. } => assert_eq!(week_code, "2026-W30"),
            other => panic!("{other:?}"),
        }
        assert_eq!(std::fs::read_to_string(&plan).unwrap(), W29);
    }

    #[test]
    fn what_the_website_shows_from_an_earlier_list_can_be_taken_off() {
        let (root, _) = house_with_an_old_plan();
        let root = root.path();
        let jot = |week, item| shopping_overlay::add_item(root, &[week], item, None, None);
        let take_off = |item| {
            let ask = format!("take {item} off the shopping list");
            matches!(
                run_fast_lane(root, &ask, on(2026, 8, 5)),
                FastLaneResult::Applied { .. }
            )
        };
        jot("2026-W27", "sunscreen").unwrap();
        assert!(!take_off("sunscreen"), "that was five weeks ago");
        jot("2026-W30", "lemons").unwrap();
        jot("2026-W30", "batteries").unwrap();
        assert!(take_off("lemons"));
        assert_eq!(jotted(root, "2026-W30"), ["batteries"]);

        // Once the website has copied them, they are items of this week.
        let list = shopping_overlay::overlay_path(root, "2026-W32");
        let carried = serde_json::json!({"carriedWeeks": {"2026-W30": ["batteries"]}});
        std::fs::write(list, carried.to_string()).unwrap();
        assert!(!take_off("batteries"), "somebody took them off there");
    }

    fn a_week_later(plan: &str) -> String {
        plan.replace("2026-07-13", "2026-07-20")
            .replace("2026-07-19", "2026-07-26")
            .replace("Mon 07-13", "Mon 07-20")
            .replace("Tue 07-14", "Tue 07-21")
            .replace("Wed 07-15", "Wed 07-22")
            .replace("Thu 07-16", "Thu 07-23")
            .replace("Fri 07-17", "Fri 07-24")
            .replace("Sat 07-18", "Sat 07-25")
            .replace("Sun 07-19", "Sun 07-26")
    }

    fn on(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    // ── one reminder comes off, or none, wherever it stands ─────────────────

    /// The plan of a week in which it is Tuesday noon. Its days are written in both ways that plans have.
    const PLAN_WITH_REMINDERS: &str = "\
# Family week

**Week of Monday 2026-07-13 to Sunday 2026-07-19**

## 3. The week at a glance

| Day | Time | Event | Source |
|---|---|---|---|
| Mon 07-13 | 09:00 | ⏰ Reminder: pay the deposit | Otto |
| Wed 07-15 | 16:00 | Dentist | Otto |
| Thu 07-16 | 09:00 | ⏰ Reminder: book the dentist | Otto |
| Friday July 17 | 17:00 | ⏰ Theo takes the trout out | Otto |
| Sat 07-18 |  | ⏰ flowers for the party | nobody we know |

## 5. Notes

| Thu 07-16 | 09:00 | ⏰ Reminder: book the dentist | Otto |
";

    struct Reminders {
        root: tempfile::TempDir,
        plan: PathBuf,
        store: PathBuf,
    }

    impl Reminders {
        /// A house with that plan, in which somebody asked for these as well, for Thursday at nine.
        fn with(asked_for: &[&str]) -> Self {
            let root = tempfile::tempdir().unwrap();
            let plan = root.path().join("plans/2026-W29-family-plan.md");
            std::fs::create_dir_all(plan.parent().unwrap()).unwrap();
            std::fs::write(&plan, PLAN_WITH_REMINDERS).unwrap();
            let mut all = AdHocStore::default();
            for text in asked_for {
                let intent = reminder::AdHocIntent {
                    due: on(2026, 7, 16).and_hms_opt(9, 0, 0).unwrap(),
                    text: text.to_string(),
                    confirmation: String::new(),
                };
                all.add(reminder::intent_to_reminder(&intent, "Clara", "otto"));
            }
            let store = AdHocStore::path(root.path());
            all.save(&store).unwrap();
            Self { root, plan, store }
        }

        /// Clara says this on Tuesday at noon.
        fn hears(&self, words: &str) -> Option<Result<Cancelled, String>> {
            let now = today().and_hms_opt(12, 0, 0).unwrap();
            let wish = reminder::parse_reminder_cancel(words, now.date()).unwrap();
            let family = ["Clara".to_string(), "Theo".to_string()];
            let owners = OwnerMap::casa_default();
            cancel_one_reminder(self.root.path(), &wish, "Clara", now, &family, &owners)
        }

        fn plan(&self) -> String {
            std::fs::read_to_string(&self.plan).unwrap()
        }

        fn asked_for(&self) -> Vec<(String, String)> {
            let all = AdHocStore::load(&self.store).reminders.into_iter();
            all.map(|r| (r.recipient, r.text)).collect()
        }
    }

    fn off(what: &str, told: &[&str]) -> Option<Result<Cancelled, String>> {
        let told = told.iter().map(|name| name.to_string()).collect();
        let what = what.to_string();
        Some(Ok(Cancelled { what, told }))
    }

    #[test]
    fn a_reminder_in_the_plan_comes_off_and_nothing_else_does() {
        for (said, what, row) in [
            (
                "cancel the reminder about the dentist",
                "book the dentist",
                "| Thu 07-16 | 09:00 | ⏰ Reminder: book the dentist | Otto |\n",
            ),
            (
                "delete my Saturday reminder",
                "flowers for the party",
                "| Sat 07-18 |  | ⏰ flowers for the party | nobody we know |\n",
            ),
        ] {
            let house = Reminders::with(&["Water the plants"]);
            assert_eq!(house.hears(said), off(what, &[]));
            assert_eq!(house.plan(), PLAN_WITH_REMINDERS.replacen(row, "", 1));
            let left = [("Clara".to_string(), "Water the plants".to_string())];
            assert_eq!(house.asked_for(), left);
        }
    }

    #[test]
    fn whoever_a_reminder_in_the_plan_was_for_is_told() {
        let house = Reminders::with(&[]);
        let said = "cancel the reminder about the trout on Friday";
        assert_eq!(
            house.hears(said),
            off("Theo takes the trout out", &["Theo"])
        );
        assert!(!house.plan().contains("trout"));
        let note = "Clara cancelled this reminder: Theo takes the trout out";
        assert_eq!(house.asked_for(), [("Theo".into(), note.into())]);
    }

    #[test]
    fn a_reminder_somebody_asked_for_comes_off_and_the_plan_stays() {
        let house = Reminders::with(&["Rotate the tyres"]);
        let said = "cancel the reminder about the tyres";
        assert_eq!(house.hears(said), off("Rotate the tyres", &[]));
        assert_eq!(house.asked_for(), []);
        assert_eq!(house.plan(), PLAN_WITH_REMINDERS);
        assert_eq!(house.hears(said), None, "it is gone already");
        let over = house.hears("cancel the reminder about the deposit");
        assert_eq!(over, None, "that was yesterday");
    }

    #[test]
    fn when_it_can_mean_two_nothing_comes_off_and_they_are_asked() {
        // One stands in the plan and the other does not; it is two all the same.
        let house = Reminders::with(&["Call the dentist"]);
        let before = std::fs::read(&house.store).unwrap();
        let question = house.hears("cancel the reminder about the dentist");
        let question = question.unwrap().unwrap_err();
        assert!(question.contains("more than one reminder about dentist"));
        assert_eq!(house.plan(), PLAN_WITH_REMINDERS);
        assert_eq!(std::fs::read(&house.store).unwrap(), before);
    }

    #[test]
    #[serial_test::serial(project_lock)]
    fn while_somebody_else_changes_the_week_nothing_comes_off() {
        let house = Reminders::with(&["Rotate the tyres"]);
        // Held from ANOTHER thread: the lock is re-entrant per (thread, path), so a
        // same-stack holder would read as this very writer re-entering.
        let held_root = house.root.path().to_path_buf();
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let (holding, held) = std::sync::mpsc::channel::<()>();
        let other = std::thread::spawn(move || {
            let lock = super::super::project_lock::acquire(
                &held_root,
                super::super::project_lock::WEEK_MUTATION,
                &super::super::project_lock::Options::waiting(2_000),
            )
            .unwrap();
            holding.send(()).unwrap();
            let _ = wait.recv();
            lock.release()
        });
        held.recv().unwrap();
        let said = house.hears("cancel the reminder about the tyres");
        assert!(said.unwrap().unwrap_err().contains("I didn't cancel that"));
        assert_eq!(house.asked_for().len(), 1);
        let _ = go.send(());
        other.join().unwrap();
    }

    // ── the week-start lane (task `week-start-engine`) ──────────────────────

    /// The plan of a week that has ALREADY ENDED — the only thing on disk in the
    /// Monday window the week-start offer is made in.
    const ENDED_W30: &str = "\
# Family week · 2026-W30 · Week of Monday July 20 – Sunday July 26

**Week of Monday 2026-07-20 to Sunday 2026-07-26**
**Status:** PUBLISHED

## 1. Dinners (planner → cook)

| Day | Slot | Dinner | Prep |
|-----|------|--------|------|
| Mon 07-20 | Vegetarian | Chickpea curry | ~35 min |
| Tue 07-21 | Fish | Baked salmon | ~30 min |

## 4. Shopping list — by store

### Greengrocer / produce
- Chard, 1 bunch
";

    /// The exact message the gateway dispatches when the family accepts the
    /// offer, carrying the request that was refused.
    const DISPATCHED: &str = "Please draft this week's family plan — start the week. \
Keep what I just asked for: \"Set Tuesday's dinner to homemade pizza.\"";

    fn monday_w31() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 7, 27).unwrap()
    }

    /// The dispatched ask is OWNED by the closed set — not handed to a composer
    /// that has no way to create a plan file.
    #[test]
    fn the_dispatched_week_start_ask_is_classified_as_week_start() {
        match classify(DISPATCHED, monday_w31()) {
            Classification::FastLane(FastLaneOp::WeekStart { carried }) => {
                assert_eq!(carried, vec!["Set Tuesday's dinner to homemade pizza."]);
            }
            other => panic!("the dispatched week-start ask was not owned: {other:?}"),
        }
    }

    /// THE ARCHIVED-WEEK TRAP. The carried quote reads exactly like a bare meal
    /// swap. If the ordinary matcher saw it first, the edit would land on the
    /// newest plan on disk — which on this Monday is the week that has already
    /// ended, the very write the offer exists to prevent.
    #[test]
    fn the_carried_quote_is_never_applied_to_the_week_that_ended() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("plans")).unwrap();
        let ended = root.path().join("plans/2026-W30-family-plan.md");
        std::fs::write(&ended, ENDED_W30).unwrap();

        let result = run_fast_lane(root.path(), DISPATCHED, monday_w31());
        let FastLaneResult::Applied { week_code, .. } = &result else {
            panic!("the week-start ask was not fulfilled: {result:?}");
        };
        assert_eq!(week_code, "2026-W31");
        assert_eq!(
            std::fs::read_to_string(&ended).unwrap(),
            ENDED_W30,
            "the carried request was written into the week that had already ended",
        );
        let drafted =
            std::fs::read_to_string(root.path().join("plans/2026-W31-family-plan.md")).unwrap();
        let doc = PlanDoc::parse("2026-W31", &drafted);
        assert!(
            doc.meal_on(NaiveDate::from_ymd_opt(2026, 7, 28).unwrap())
                .map(|m| m.dish.to_lowercase().contains("homemade pizza"))
                .unwrap_or(false),
            "the drafted week does not carry the requested edit:\n{drafted}",
        );
    }

    /// Accepting the offer twice never erases the week the first yes created.
    #[test]
    fn a_second_yes_answers_honestly_and_overwrites_nothing() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("plans")).unwrap();
        std::fs::write(root.path().join("plans/2026-W30-family-plan.md"), ENDED_W30).unwrap();

        assert!(matches!(
            run_fast_lane(root.path(), DISPATCHED, monday_w31()),
            FastLaneResult::Applied { .. }
        ));
        let first =
            std::fs::read_to_string(root.path().join("plans/2026-W31-family-plan.md")).unwrap();

        let again = run_fast_lane(root.path(), DISPATCHED, monday_w31());
        let FastLaneResult::Answered { lane, reply } = &again else {
            panic!("a second acceptance was not answered honestly: {again:?}");
        };
        assert_eq!(lane, "week-already-started");
        assert!(!reply.to_lowercase().contains("started this week's plan"));
        assert_eq!(
            std::fs::read_to_string(root.path().join("plans/2026-W31-family-plan.md")).unwrap(),
            first,
            "a repeated acceptance rewrote the week",
        );
    }

    /// A carried request the closed set cannot express writes NO week — the
    /// heavy pipeline takes the turn instead of a plan landing without it.
    #[test]
    fn a_week_is_never_drafted_without_the_request_it_carried() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("plans")).unwrap();
        std::fs::write(root.path().join("plans/2026-W30-family-plan.md"), ENDED_W30).unwrap();

        let result = run_fast_lane(
            root.path(),
            "Please draft this week's family plan — start the week. Keep what I asked for: \
             \"Rebalance the whole week around the travel.\"",
            monday_w31(),
        );
        assert!(
            matches!(result, FastLaneResult::Fallback { .. }),
            "an unfulfillable carry must defer, got {result:?}",
        );
        assert!(
            !root.path().join("plans/2026-W31-family-plan.md").exists(),
            "a week was drafted without the request the family carried into it",
        );
    }

    /// A long-day-cell household (`Tuesday July 28`) is editable too — the shape
    /// the kiosk's own writer produces.
    #[test]
    fn a_long_day_cell_row_is_editable() {
        let long = "\
# Family week · 2026-W29

**Week of Monday 2026-07-13 to Sunday 2026-07-19**
**Status:** PUBLISHED

## 1. Meals (planner → cook)

| Day | Kind | Dinner | Time at the stove |
|-----|------|--------|-------------------|
| Tuesday July 14 | Fish | Baked hake | ~25 min |
";
        let edited = apply_to_content(
            "2026-W29",
            long,
            &FastLaneOp::MealSwap {
                day: Weekday::Tue,
                dish: "homemade pizza".into(),
            },
        )
        .expect("a long day cell must be editable");
        assert!(edited.contains("homemade pizza"), "{edited}");
    }

    /// …and a first cell that merely STARTS like a weekday is not a day row.
    #[test]
    fn a_lookalike_first_cell_is_not_a_day_row() {
        let sneaky = "\
# Family week · 2026-W29

**Week of Monday 2026-07-13 to Sunday 2026-07-19**
**Status:** PUBLISHED

## 1. Meals (planner → cook)

| Day | Kind | Dinner | Prep |
|-----|------|--------|------|
| Monthly total | — | 21 dinners | — |
";
        assert!(
            apply_to_content(
                "2026-W29",
                sneaky,
                &FastLaneOp::MealSwap {
                    day: Weekday::Mon,
                    dish: "tacos".into(),
                },
            )
            .is_err()
        );
    }

    /// THE OTHER ENGINE PATH THAT REWRITES A PLAN FILE (docs/42 §9(1)). The
    /// conversational edit is a read-modify-write over bytes the gateway also
    /// writes, so it takes the same `week-mutation` lock — and when it cannot,
    /// the plan is left BYTE-IDENTICAL and the family is told nothing was saved.
    /// Falling through to the heavy pipeline here would be a fail-open with extra
    /// steps.
    #[test]
    #[serial_test::serial(project_lock)]
    fn a_plan_edit_is_refused_and_writes_nothing_while_the_week_is_locked() {
        let dir = tempfile::tempdir().unwrap();
        let plans = dir.path().join("plans");
        std::fs::create_dir_all(&plans).unwrap();
        let plan_path = plans.join("2026-W29-family-plan.md");
        std::fs::write(&plan_path, W29).unwrap();

        // Another writer — another thread, because re-entrancy is keyed per
        // (thread, lock path), so a same-stack holder would be recognised as this
        // very writer re-entering rather than as contention.
        let root = dir.path().to_path_buf();
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let (holding, held) = std::sync::mpsc::channel::<()>();
        let other = std::thread::spawn(move || {
            let lock = super::super::project_lock::acquire(
                &root,
                super::super::project_lock::WEEK_MUTATION,
                &super::super::project_lock::Options::waiting(2_000),
            )
            .unwrap();
            holding.send(()).unwrap();
            let _ = wait.recv();
            lock.release()
        });
        held.recv().unwrap();

        match run_fast_lane(
            dir.path(),
            "set tuesday's dinner to homemade pizza",
            today(),
        ) {
            FastLaneResult::Answered { reply, lane } => {
                assert_eq!(lane, "week-lock-busy");
                let low = reply.to_lowercase();
                assert!(low.contains("didn't save"), "{reply:?}");
                assert!(!low.starts_with("done"), "{reply:?}");
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
        assert_eq!(
            std::fs::read_to_string(&plan_path).unwrap(),
            W29,
            "NOT ONE BYTE MOVES while another process holds the week"
        );

        let _ = go.send(());
        other.join().unwrap();
        // And the same edit lands the moment the other writer lets go.
        match run_fast_lane(
            dir.path(),
            "set tuesday's dinner to homemade pizza",
            today(),
        ) {
            FastLaneResult::Applied { .. } => {}
            other => panic!("expected the edit to apply once unlocked, got {other:?}"),
        }
        assert!(
            std::fs::read_to_string(&plan_path)
                .unwrap()
                .to_lowercase()
                .contains("homemade pizza")
        );
    }
}

#[cfg(test)]
mod packaging_word_is_not_a_purchase_on_its_own {
    use super::*;
    use crate::notify::shopping_language as lang;

    fn day() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 7, 14).unwrap()
    }

    /// THE TURN THAT BROKE IT (2026-08-18). The house had said the calendar was clear; the family
    /// corrected it and asked for the feedback to be passed on. The answer was
    /// "Done — kids can you tell this to the developer of casa on the shopping list 🛒".
    ///
    /// Nothing here names the list, so it had to clear the unscoped gate, and it did: the bare
    /// `\bcan\b` in the packaging vocabulary made "can you tell this…" read as a purchase.
    #[test]
    fn a_correction_containing_can_you_is_not_a_shopping_row() {
        let msg = "It is not true actually I have to pick up the kids can you tell this to the developer of casa";
        match classify(msg, day()) {
            Classification::FastLane(op) => {
                panic!("a correction was applied as a fast-lane edit: {op:?}")
            }
            other => {
                // The composer must get it — that is where a complaint can be answered.
                assert!(
                    matches!(other, Classification::Fallback(_)),
                    "expected the composer to handle it, got {other:?}"
                );
            }
        }
    }

    #[test]
    fn modal_can_is_not_grocery_evidence_but_a_can_of_something_is() {
        // The false positive, at the predicate.
        assert!(!lang::plausible_grocery(
            "can you tell this to the developer"
        ));
        assert!(!lang::plausible_grocery("can we talk later"));
        assert!(!lang::plausible_grocery("box him in"));
        // …and the true positives a unit construction must keep.
        assert!(lang::plausible_grocery("a can of chopped tomatoes"));
        assert!(lang::plausible_grocery("2 cans of chickpeas"));
        assert!(lang::plausible_grocery("bottle of olive oil"));
        assert!(lang::plausible_grocery("another pack of batteries"));
        assert!(lang::plausible_grocery("half a dozen eggs"));
    }

    #[test]
    fn the_ordinary_shopping_adds_still_land() {
        // Regression net: the shapes families actually use must be untouched by the fix.
        for msg in [
            "add milk to the shopping list",
            "add a can of tomatoes to the shopping list",
            "we are out of olive oil - add olive oil",
        ] {
            match classify(msg, day()) {
                Classification::FastLane(FastLaneOp::ShoppingAdd { item }) => {
                    assert!(!item.is_empty(), "{msg:?} produced an empty item");
                }
                other => panic!("{msg:?} should still be a shopping add, got {other:?}"),
            }
        }
    }
}
