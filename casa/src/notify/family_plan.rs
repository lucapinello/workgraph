//! Parser for the family weekly-plan markdown files (`plans/*.md`).
//!
//! The family team drafts one plan per ISO week as a markdown document (see
//! `plans/2026-W29-family-plan.md`). The Telegram family commands
//! (`/dinner`, `/shopping`, `/week`) answer from these files — never from
//! placeholders — so this module turns a plan's prose+tables into structured
//! data a compose function can read.
//!
//! # What it extracts
//!
//! * the week's date range (`**Week of Monday 2026-07-13 → Sunday 2026-07-19**`)
//!   and its publish `Status`,
//! * the **dinners** table (`## 1. Dinners (…)`) as one [`Meal`] per day
//!   (`## 1. Meals` remains a supported legacy alias),
//! * the **shopping list** (`## 4. Shopping list`) as [`ShoppingSection`]s
//!   (one per `###` store heading) with their bullet items,
//! * the **workouts** (`## 2. Workouts`) as [`WorkoutDay`]s per person.
//!
//! Parsing is deliberately tolerant: headings are matched by their leading
//! `## N. <keyword>` / `### <text>` shape (a leading emoji on a store heading is
//! fine), table rows are split on `|`, and anything it does not recognise is
//! skipped rather than erroring — a half-written plan still yields whatever
//! sections are present. Everything here is pure (parse-from-string), so the
//! compose functions and their tests never need a live filesystem.

use std::path::{Path, PathBuf};

use chrono::{Datelike, NaiveDate, Weekday};

/// True when an H2 title names the weekly meals table. Production plans use a
/// numbered `Dinners` heading while older fixtures and hand-written plans use
/// `Meal plan` or `Meals`; every reader and writer must share this predicate.
pub fn is_meals_section_heading(heading: &str) -> bool {
    heading
        .to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| matches!(word, "meal" | "meals" | "dinner" | "dinners"))
}

/// One dinner slot from the meal-plan table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Meal {
    /// Three-letter weekday as written in the plan, e.g. `"Mon"`.
    pub weekday: String,
    /// The concrete date, resolved from the `MM-DD` cell against the plan's
    /// year. `None` if the cell could not be parsed.
    pub date: Option<NaiveDate>,
    /// Slot type, e.g. `"Fish"`, `"Vegetarian"`, `"Leftover / flex"`.
    pub slot: String,
    /// The dish, e.g. `"Prawn & garlic linguine"`.
    pub dish: String,
    /// Prep time as written, e.g. `"~25 min"` (may be empty).
    pub prep: String,
}

/// One store section of the shopping list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShoppingSection {
    /// The `###` heading text, with any leading emoji kept, e.g.
    /// `"🐟 Fishmonger / market (Sat 07-18, fresh)"`.
    pub heading: String,
    /// The bullet items under the heading (leading `- ` stripped).
    pub items: Vec<String>,
}

/// One row of the table with everything that happens in the week, see [`begins_the_calendar`].
///
/// The calendar merges cook slots, sessions, and standing events — and, crucially
/// for the reminder engine, any **reminder rows** the family drafts, e.g.
/// `| Tue 07-14 | 19:30 | ⏰ Reminder: Theo PT check-in (if unanswered) | Otto |`.
/// The engine ([`crate::notify::reminder`]) reads these rows and fires the ones
/// shaped like reminders at their `date`+`time`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalendarEvent {
    /// Three-letter weekday as written, e.g. `"Tue"`.
    pub weekday: String,
    /// Concrete date resolved from the `MM-DD` day cell against the plan year.
    /// `None` when the cell could not be parsed.
    pub date: Option<NaiveDate>,
    /// Clock time as written in the Time column, e.g. `"19:30"` (may be empty).
    pub time: String,
    /// The Event column text, emoji kept, markdown stripped, e.g.
    /// `"⏰ Reminder: Theo PT check-in (if unanswered)"`.
    pub event: String,
    /// The Source column, e.g. `"Otto"` — which voice owns the row.
    pub source: String,
}

/// One workout session from a person's workout table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkoutDay {
    /// The person the block belongs to, e.g. `"Theo"`, `"Clara"`.
    pub person: String,
    /// Three-letter weekday, e.g. `"Mon"`.
    pub weekday: String,
    /// Session label, e.g. `"Lower (strength)"`.
    pub session: String,
}

/// A parsed weekly plan document.
#[derive(Debug, Clone, Default)]
pub struct PlanDoc {
    /// The file it was read from, see [`load_plans`].
    pub path: PathBuf,
    /// The ISO week code from the filename, e.g. `"2026-W29"`.
    pub week_code: String,
    /// Monday of the plan week, from the `**Week of Monday …**` line.
    pub start: Option<NaiveDate>,
    /// Sunday of the plan week.
    pub end: Option<NaiveDate>,
    /// Publish status word, e.g. `"DRAFT"`, `"PUBLISHED"` (uppercased first
    /// token of the `**Status:**` line). Empty if absent.
    pub status: String,
    /// Dinners, in day order.
    pub meals: Vec<Meal>,
    /// Shopping list, in store-section order.
    pub shopping: Vec<ShoppingSection>,
    /// Workout sessions, in document order.
    pub workouts: Vec<WorkoutDay>,
    /// Calendar projection rows, in document order (source of reminder rows).
    pub calendar: Vec<CalendarEvent>,
}

/// Which `## N.` section the scanner is currently inside.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    None,
    Meals,
    Shopping,
    Workouts,
    Calendar,
    Other,
}

impl PlanDoc {
    /// Parse a plan from its `week_code` (filename stem) and markdown `content`.
    pub fn parse(week_code: &str, content: &str) -> Self {
        let mut doc = PlanDoc {
            week_code: week_code.to_string(),
            ..Default::default()
        };
        let year = parse_year(week_code);
        // The plan's Monday, from the filename's ISO week. Anchors day-cell dates so
        // a plan whose week crosses New Year (a `2026-W53` file naming `January 2`)
        // resolves to the right year, and backs the range fallback below.
        let anchor = iso_week_monday(week_code);

        let mut section = Section::None;
        // Current workout person (set by the `### <Person> — …` heading inside
        // the Workouts section).
        let mut workout_person: Option<String> = None;

        for raw in content.lines() {
            let line = raw.trim();

            // --- Front-matter lines (any section) -----------------------------
            if doc.start.is_none() && line.contains("Week of") {
                let dates = find_iso_dates(line);
                if dates.len() >= 2 {
                    doc.start = Some(dates[0]);
                    doc.end = Some(dates[1]);
                } else {
                    // The live plans head with a MONTH-NAME range, not an ISO one:
                    //   `**Week of Monday October 5 → Sunday October 11**`
                    // `find_iso_dates` sees no `YYYY-MM-DD` token there, so before
                    // this the range was never read and `covers()` answered false
                    // for every plan this household writes.
                    let named = find_month_name_dates(line, anchor, year);
                    if named.len() >= 2 {
                        doc.start = Some(named[0]);
                        doc.end = Some(named[1]);
                    }
                }
            }
            if doc.status.is_empty() {
                if let Some(rest) = line.strip_prefix("**Status:**") {
                    doc.status = rest
                        .trim()
                        .split(|c: char| c.is_whitespace() || c == '—' || c == '-')
                        .find(|w| !w.is_empty())
                        .unwrap_or("")
                        .trim_matches('*')
                        .to_ascii_uppercase();
                }
            }

            // --- Section headings ---------------------------------------------
            if let Some(h2) = line.strip_prefix("## ") {
                let low = h2.to_ascii_lowercase();
                section = if is_meals_section_heading(h2) {
                    Section::Meals
                } else if low.contains("shopping") {
                    Section::Shopping
                } else if low.contains("workout") {
                    Section::Workouts
                } else if low.contains("calendar") {
                    Section::Calendar
                } else {
                    Section::Other
                };
                workout_person = None;
                continue;
            }

            // A `###` heading: a store section (Shopping) or a person (Workouts).
            if let Some(h3) = line.strip_prefix("### ") {
                match section {
                    Section::Shopping => doc.shopping.push(ShoppingSection {
                        heading: strip_md(h3.trim()),
                        items: Vec::new(),
                    }),
                    Section::Workouts => {
                        // "Theo — strength focus (…)" → person = "Theo".
                        let person = h3.split(['—', '-']).next().unwrap_or(h3).trim().to_string();
                        workout_person = Some(person);
                    }
                    _ => {}
                }
                continue;
            }

            // --- Section bodies ------------------------------------------------
            if begins_the_calendar(line) {
                section = Section::Calendar;
                continue;
            }
            match section {
                Section::Meals => {
                    if let Some(cells) = table_row(line) {
                        // Columns: Day | Slot | Dish | Prep | …
                        if cells.len() >= 3 && !is_header_or_rule(&cells) {
                            let (weekday, date) = parse_day_cell(&cells[0], anchor, year);
                            if !weekday.is_empty() {
                                doc.meals.push(Meal {
                                    weekday,
                                    date,
                                    slot: strip_md(&cells[1]),
                                    dish: strip_md(&cells[2]),
                                    prep: strip_md(cells.get(3).map(|s| s.as_str()).unwrap_or("")),
                                });
                            }
                        }
                    }
                }
                Section::Shopping => {
                    if let Some(item) = line.strip_prefix("- ") {
                        if let Some(sec) = doc.shopping.last_mut() {
                            sec.items.push(strip_md(item.trim()));
                        }
                    }
                }
                Section::Calendar => {
                    if let Some(cells) = table_row(line) {
                        // Columns: Day | Time | Event | Source
                        if cells.len() >= 3 && !is_header_or_rule(&cells) {
                            let (weekday, date) = parse_day_cell(&cells[0], anchor, year);
                            if !weekday.is_empty() {
                                doc.calendar.push(CalendarEvent {
                                    weekday,
                                    date,
                                    time: strip_md(&cells[1]),
                                    event: strip_md(&cells[2]),
                                    source: strip_md(
                                        cells.get(3).map(|s| s.as_str()).unwrap_or(""),
                                    ),
                                });
                            }
                        }
                    }
                }
                Section::Workouts => {
                    if let (Some(person), Some(cells)) = (workout_person.as_ref(), table_row(line))
                    {
                        // Columns: Day | Session | Structure
                        if cells.len() >= 2 && !is_header_or_rule(&cells) {
                            let (weekday, _date) = parse_day_cell(&cells[0], anchor, year);
                            if !weekday.is_empty() {
                                doc.workouts.push(WorkoutDay {
                                    person: person.clone(),
                                    weekday,
                                    session: cells[1].clone(),
                                });
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        // `covers()` is the gate every plan reader asks ("is this the week we are
        // in?"). If the header named no range we could read, fall back to the ISO
        // week code in the filename — the one part of a plan's identity that is
        // always present and always machine-derived (`NEXT_WEEK="$(date … +%G-W%V)"`).
        // Kept as a FALLBACK rather than the primary so a header that disagrees with
        // its own filename still wins, as it did before.
        if doc.start.is_none() || doc.end.is_none() {
            if let Some((start, end)) = iso_week_range(week_code) {
                doc.start = Some(start);
                doc.end = Some(end);
            }
        }

        doc
    }

    /// True when `day` falls within this plan's `[start, end]` week (inclusive).
    /// Always false when the range failed to parse.
    pub fn covers(&self, day: NaiveDate) -> bool {
        match (self.start, self.end) {
            (Some(s), Some(e)) => s <= day && day <= e,
            _ => false,
        }
    }

    /// The dinner for `day`: the row with that date, or else the row with that
    /// weekday. A weekday without a date means the week this plan is for: it says
    /// nothing about the same weekday of another week.
    pub fn meal_on(&self, day: NaiveDate) -> Option<&Meal> {
        let dated = self.meals.iter().find(|m| m.date == Some(day));
        let named = || self.meals.iter().find(|m| self.is_day(&m.weekday, day));
        dated.or_else(named)
    }

    /// What the plan's calendar has on `day`, in document order.
    pub fn calendar_on(&self, day: NaiveDate) -> impl Iterator<Item = &CalendarEvent> {
        self.calendar.iter().filter(move |e| match e.date {
            Some(date) => date == day,
            None => self.is_day(&e.weekday, day),
        })
    }

    /// The training on `day`, in document order.
    pub fn workouts_on(&self, day: NaiveDate) -> impl Iterator<Item = &WorkoutDay> {
        self.workouts
            .iter()
            .filter(move |w| self.is_day(&w.weekday, day))
    }

    /// Whether `weekday`, as written in this plan, is `day`.
    fn is_day(&self, weekday: &str, day: NaiveDate) -> bool {
        self.covers(day) && weekday_matches(weekday, day)
    }
}

/// Load and parse the weekly plans under `dir` (the workgraph project root):
/// ONE document per ISO week, sorted by `week_code` so the newest week is last.
/// A missing `plans/` directory yields an empty vec (not an error) — the
/// commands then report honestly that there is no plan yet.
///
/// TWO GATES, both mirroring the gateway (claw3d-bridge/src/weekSource.mjs), and
/// both there because "the newest `.md` in `plans/` whose name carries a week
/// code" is NOT the same thing as "the household's plan of record":
///
///   1. CANDIDACY ([`is_week_plan_candidate_stem`]) — a parked
///      `-dinner-suggestions` note, a `.draft.md` half-file, and the editorial
///      roles (`-review`, `-notes`, `-scratch`, `-wip`, `-summary`, `-check-in`)
///      are not plans. THE LIVE HAZARD this closes: a review file for the current
///      week — prose "## Dinners", zero meals — was returned as the plan of
///      record, and `week_start`'s `plan_covering` read it as "this week is
///      already planned".
///   2. SELECTION — several files legitimately target one week (the canonical
///      plan plus `-workouts` / `-recipes` / `-skeleton` companions). Before
///      this collapse both landed in the vec under the same week code and
///      readers got whichever `read_dir` happened to yield first, so
///      an empty companion could shadow the real plan. We keep the RICHEST
///      parse per week ([`plan_content_score`]), the canonical `-family-plan`
///      wins ties, then newest mtime. A companion therefore still represents its
///      week when the family plan is missing (flow 35 — the workouts card still
///      renders over an honest not-planned meals surface) and never when it is
///      present.
pub fn load_plans(dir: &Path) -> Vec<PlanDoc> {
    let plans_dir = dir.join("plans");
    // week code → (doc, content score, canonical?, mtime) — the incumbent for
    // that week and the keys that decide whether a later file unseats it.
    let mut best: Vec<(PlanDoc, usize, bool, std::time::SystemTime)> = Vec::new();
    let entries = match std::fs::read_dir(&plans_dir) {
        Ok(e) => e,
        Err(_) => return Vec::new(),
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        let stem = match path.file_stem().and_then(|s| s.to_str()) {
            Some(s) => s,
            None => continue,
        };
        if !is_week_plan_candidate_stem(stem) {
            continue;
        }
        // Only weekly-plan files (`2026-W29-family-plan`), keyed by week code.
        let week_code = match week_code_from_stem(stem) {
            Some(w) => w,
            None => continue,
        };
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        let mut doc = PlanDoc::parse(&week_code, &content);
        doc.path = path.clone();
        let score = plan_content_score(&doc);
        let canonical = is_family_plan_stem(stem);
        let mtime = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        match best.iter_mut().find(|(d, ..)| d.week_code == week_code) {
            Some(slot) => {
                let beats = (score, canonical, mtime) > (slot.1, slot.2, slot.3);
                if beats {
                    *slot = (doc, score, canonical, mtime);
                }
            }
            None => best.push((doc, score, canonical, mtime)),
        }
    }
    let mut docs: Vec<PlanDoc> = best.into_iter().map(|(d, ..)| d).collect();
    docs.sort_by(|a, b| a.week_code.cmp(&b.week_code));
    docs
}

/// The plan for the week `day` is in. `None` when nobody has made one: then nothing is
/// planned for that day, whatever the plans of other weeks say.
pub fn plan_for(plans: &[PlanDoc], day: NaiveDate) -> Option<&PlanDoc> {
    plans.iter().find(|p| p.covers(day))
}

/// Full weekday name for a date, e.g. `Monday`.
pub fn long_weekday(day: NaiveDate) -> &'static str {
    match day.weekday() {
        Weekday::Mon => "Monday",
        Weekday::Tue => "Tuesday",
        Weekday::Wed => "Wednesday",
        Weekday::Thu => "Thursday",
        Weekday::Fri => "Friday",
        Weekday::Sat => "Saturday",
        Weekday::Sun => "Sunday",
    }
}

/// Full weekday name from a three-letter code (`"Mon"` → `"Monday"`). Returns
/// the input unchanged when it is not a recognised abbreviation.
pub fn expand_weekday(short: &str) -> String {
    match short.to_ascii_lowercase().as_str() {
        "mon" => "Monday".to_string(),
        "tue" => "Tuesday".to_string(),
        "wed" => "Wednesday".to_string(),
        "thu" => "Thursday".to_string(),
        "fri" => "Friday".to_string(),
        "sat" => "Saturday".to_string(),
        "sun" => "Sunday".to_string(),
        _ => short.to_string(),
    }
}

/// Three-letter weekday code for a date. NOT the shape the plan writes — plans
/// write the full name (`"Monday"`) — so this is only ever the *prefix* to compare
/// against. See [`weekday_matches`].
fn short_weekday(day: NaiveDate) -> &'static str {
    match day.weekday() {
        Weekday::Mon => "Mon",
        Weekday::Tue => "Tue",
        Weekday::Wed => "Wed",
        Weekday::Thu => "Thu",
        Weekday::Fri => "Fri",
        Weekday::Sat => "Sat",
        Weekday::Sun => "Sun",
    }
}

/// Strip the common inline-markdown emphasis markers (`**bold**`, `*italic*`,
/// `` `code` ``) so plan text reads cleanly on a phone. Leaves the words intact.
fn strip_md(s: &str) -> String {
    s.replace("**", "").replace('`', "").replace('*', "")
}

/// Split a markdown table row `| a | b | c |` into trimmed cells. Returns
/// `None` for non-table lines.
fn table_row(line: &str) -> Option<Vec<String>> {
    if !line.starts_with('|') {
        return None;
    }
    let inner = line.trim_matches('|');
    Some(inner.split('|').map(|c| c.trim().to_string()).collect())
}

/// Whether the table with everything that happens in the week begins with this line: "Day | Time | …". The
/// section it stands in has whatever name the planner gives it, like "The week at a glance".
pub fn begins_the_calendar(line: &str) -> bool {
    let columns = table_row(line).unwrap_or_default();
    let named = |i: usize, name| columns.get(i).is_some_and(|c| c.eq_ignore_ascii_case(name));
    named(0, "day") && named(1, "time")
}

/// True for a header row (`Day | Slot | …`) or a `|---|---|` rule row, which we
/// skip rather than treat as data.
fn is_header_or_rule(cells: &[String]) -> bool {
    let first = cells[0].to_ascii_lowercase();
    if first == "day" {
        return true;
    }
    // Separator rule: every cell is only dashes/colons/spaces.
    cells
        .iter()
        .all(|c| !c.is_empty() && c.chars().all(|ch| ch == '-' || ch == ':' || ch == ' '))
        || cells
            .iter()
            .any(|c| c.chars().all(|ch| ch == '-') && !c.is_empty())
}

/// True when a plan day cell's weekday token names `day`'s weekday.
///
/// The cell may carry either the full name the live plans write (`"Monday"`) or
/// the three-letter code the older fixtures use (`"Mon"`); both must match. The
/// first three letters are the shared prefix, so that is what we compare —
/// comparing a three-letter abbreviation for EQUALITY against a full name could
/// never succeed, which is why `meal_on` returned `None` for every dinner in
/// every plan this household writes.
fn weekday_matches(cell_weekday: &str, day: NaiveDate) -> bool {
    match cell_weekday.trim().get(..3) {
        Some(prefix) => prefix.eq_ignore_ascii_case(short_weekday(day)),
        None => false,
    }
}

/// Parse a day cell into (`weekday`, date). Two shapes are live:
///
/// * `"Mon 07-13"` — the older fixture form (numeric month-day), and
/// * `"Monday October 5"` — what the current plans actually write.
///
/// The date is `None` when neither shape resolves; callers then fall back to
/// matching on the weekday name ([`weekday_matches`]).
fn parse_day_cell(
    cell: &str,
    anchor: Option<NaiveDate>,
    year: Option<i32>,
) -> (String, Option<NaiveDate>) {
    let mut parts = cell.split_whitespace();
    let weekday = parts.next().unwrap_or("").to_string();
    let rest: Vec<&str> = parts.collect();
    let date = rest
        .first()
        .and_then(|md| parse_month_day(md, year))
        .or_else(|| parse_named_month_day(&rest, anchor, year));
    (weekday, date)
}

/// Resolve a month/day pair to a concrete date, choosing among the plan's ISO year
/// and its neighbours by which lands NEAREST the plan's Monday.
///
/// Needed at both ends of a year-crossing week: a plan filed as `2026-W53` runs
/// Mon 2026-12-28 → Sun 2027-01-03, so its "December 28" cell belongs to 2026
/// while its "January 3" cell belongs to 2027 — and the filename's own year is
/// the only hint we have.
fn resolve_named_date(
    month: u32,
    day: u32,
    anchor: Option<NaiveDate>,
    year_hint: Option<i32>,
) -> Option<NaiveDate> {
    let year_hint = year_hint.or_else(|| anchor.map(|a| a.year()))?;
    let mut best: Option<(i64, NaiveDate)> = None;
    // The hint first, so that with no anchor to compare against a tie keeps it.
    for y in [year_hint, year_hint + 1, year_hint - 1] {
        if let Some(d) = NaiveDate::from_ymd_opt(y, month, day) {
            let dist = anchor.map_or(0, |a| (d - a).num_days().abs());
            if best.is_none_or(|(best_dist, _)| dist < best_dist) {
                best = Some((dist, d));
            }
        }
    }
    best.map(|(_, d)| d)
}

/// Resolve a `["October", "5,", …]` tail against the plan's week.
fn parse_named_month_day(
    tokens: &[&str],
    anchor: Option<NaiveDate>,
    year: Option<i32>,
) -> Option<NaiveDate> {
    let month = tokens.first().and_then(|t| month_number(t))?;
    let day = tokens.get(1).and_then(|t| leading_number(t))?;
    resolve_named_date(month, day, anchor, year)
}

/// Month number for an English month name, full or three-letter (case-insensitive).
fn month_number(name: &str) -> Option<u32> {
    let low = name.trim().to_ascii_lowercase();
    let head = low.get(..3)?;
    const MONTHS: [&str; 12] = [
        "january",
        "february",
        "march",
        "april",
        "may",
        "june",
        "july",
        "august",
        "september",
        "october",
        "november",
        "december",
    ];
    MONTHS
        .iter()
        .position(|m| m.starts_with(head))
        .map(|i| i as u32 + 1)
}

/// The leading run of digits in a token (`"5,"` → `5`).
fn leading_number(token: &str) -> Option<u32> {
    let digits: String = token.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() {
        None
    } else {
        digits.parse().ok()
    }
}

/// Parse `"07-13"` against a year into a `NaiveDate`.
fn parse_month_day(md: &str, year: Option<i32>) -> Option<NaiveDate> {
    let year = year?;
    let (m, d) = md.split_once('-')?;
    let month: u32 = m.trim().parse().ok()?;
    let day: u32 = d.trim().parse().ok()?;
    NaiveDate::from_ymd_opt(year, month, day)
}

/// Pull the 4-digit year out of a week code like `2026-W29`.
fn parse_year(week_code: &str) -> Option<i32> {
    week_code.split('-').next()?.parse().ok()
}

/// Find all `YYYY-MM-DD` dates in a line, in order.
fn find_iso_dates(line: &str) -> Vec<NaiveDate> {
    let mut out = Vec::new();
    for token in line.split(|c: char| !(c.is_ascii_digit() || c == '-')) {
        if token.len() == 10 {
            if let Ok(d) = NaiveDate::parse_from_str(token, "%Y-%m-%d") {
                out.push(d);
            }
        }
    }
    out
}

/// Find `October 5`-style dates in a line, in order, resolved against `year`.
///
/// The live plans head with
/// `**Week of Monday October 5 → Sunday October 11**`, which carries no
/// `YYYY-MM-DD` token at all — so [`find_iso_dates`] returns nothing for it and
/// the plan's range went unread.
fn find_month_name_dates(
    line: &str,
    anchor: Option<NaiveDate>,
    year: Option<i32>,
) -> Vec<NaiveDate> {
    let toks: Vec<&str> = line
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i + 1 < toks.len() {
        if let (Some(month), Some(day)) = (month_number(toks[i]), leading_number(toks[i + 1])) {
            if let Some(d) = resolve_named_date(month, day, anchor, year) {
                out.push(d);
                i += 2;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// Parse an ISO week code like `"2026-W41"` into `(iso_year, iso_week)`.
fn parse_iso_week(week_code: &str) -> Option<(i32, u32)> {
    let (y, w) = week_code.split_once('-')?;
    let year: i32 = y.trim().parse().ok()?;
    let week: u32 = w.trim().trim_start_matches(['W', 'w']).parse().ok()?;
    if week == 0 || week > 53 {
        return None;
    }
    Some((year, week))
}

/// The Monday of the ISO week named by a code like `"2026-W41"`.
fn iso_week_monday(week_code: &str) -> Option<NaiveDate> {
    let (year, week) = parse_iso_week(week_code)?;
    NaiveDate::from_isoywd_opt(year, week, Weekday::Mon)
}

/// The Monday..Sunday range named by an ISO week code.
fn iso_week_range(week_code: &str) -> Option<(NaiveDate, NaiveDate)> {
    let (year, week) = parse_iso_week(week_code)?;
    let mon = NaiveDate::from_isoywd_opt(year, week, Weekday::Mon)?;
    let sun = NaiveDate::from_isoywd_opt(year, week, Weekday::Sun)?;
    Some((mon, sun))
}

/// A `plans/<week>-dinner-suggestions.md` note is a SIDE-CHANNEL, never a plan of
/// record: it is where the family's dinner choices are parked for a week that has
/// no plan file yet. Its filename stem carries a week code, so every "is this a
/// plan for week W" test that looks only at the code sees it as one — which is how
/// a parked-suggestions note became a phantom "plan" titled "Dinner suggestions for
/// the week of …". The gateway has excluded the suffix since the note was
/// introduced (`discoverPlanFiles`, claw3d-bridge/src/weekSource.mjs); this is the
/// same rule on the engine side, in the one place both readers share.
pub fn is_sidecar_stem(stem: &str) -> bool {
    let low = stem.to_ascii_lowercase();
    low.ends_with("-dinner-suggestions") || low.ends_with("-dinner-suggestion")
}

/// The EDITORIAL roles a planning agent parks beside a plan: a review, a
/// work-in-progress draft, scratch notes, a summary, a check-in. Mirrors the
/// gateway's `PLAN_AUX_ROLE_RE` (claw3d-bridge/src/weekSource.mjs) plus the
/// `<name>.draft.md` atomic-publish half-file that `discoverPlanFiles` skips.
///
/// Matched by ROLE SUFFIX, never by persona: the incident file was
/// `<week>-nora-review.md`, and the next one will carry a different name. A
/// review of the family plan (`<week>-family-plan-review.md`) is a review — the
/// suffix decides, not the `family-plan` substring.
pub fn is_aux_role_stem(stem: &str) -> bool {
    let low = stem.to_ascii_lowercase();
    if low.ends_with(".draft") {
        return true;
    }
    [
        "-review",
        "-reviews",
        "-draft",
        "-drafts",
        "-note",
        "-notes",
        "-scratch",
        "-wip",
        "-summary",
        "-checkin",
        "-check-in",
    ]
    .iter()
    .any(|role| low.ends_with(role))
}

/// Is this filename stem a WEEK-PLAN CANDIDATE — a file that may represent its
/// ISO week as the plan of record?
///
/// This is the engine half of a rule the gateway has enforced for longer
/// (`discoverPlanFiles` ∧ `isWeekPlanCandidate`, claw3d-bridge/src/weekSource.mjs).
/// The two sides are pinned equivalent by `tests/fixtures/plan_file_candidates.json`
/// — see the test at the bottom of this file and the gateway's
/// `claw3d-bridge/test/planCandidateParity.test.mjs`.
///
/// EXCLUDED: the parked `-dinner-suggestions` side channel, any `.draft.md`
/// half-written file, and the editorial roles ([`is_aux_role_stem`]).
///
/// NOT EXCLUDED, on purpose: a `-workouts` / `-recipes` / `-skeleton` companion.
/// Those carry REAL week content (flow 35: when the family plan is momentarily
/// lost, the surviving workouts companion still renders its Moving card). They
/// simply lose selection to the richer canonical plan on content score — see
/// [`plan_content_score`] and [`load_plans`] — rather than being filtered out.
pub fn is_week_plan_candidate_stem(stem: &str) -> bool {
    if is_sidecar_stem(stem) {
        return false;
    }
    let low = stem.to_ascii_lowercase();
    if low.ends_with(".draft") {
        return false;
    }
    // The canonical week plan always qualifies (mirrors the gateway's early
    // return), so a role word inside the household's own plan name can never
    // disqualify it.
    if low.ends_with("-family-plan") {
        return true;
    }
    !is_aux_role_stem(stem)
}

/// [`is_week_plan_candidate_stem`] at the FILE level: `2026-W31-nora-review.md`
/// rather than its stem. Requires a markdown extension and a readable week code,
/// so this is the complete engine-side answer to the gateway's
/// `discoverPlanFiles` ∧ `isWeekPlanCandidate` — the shape the shared fixture
/// list is written in.
pub fn is_week_plan_candidate_file(name: &str) -> bool {
    let path = Path::new(name);
    if !path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("md"))
        .unwrap_or(false)
    {
        return false;
    }
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
        return false;
    };
    week_code_from_stem(stem).is_some() && is_week_plan_candidate_stem(stem)
}

/// True for the canonical `…-family-plan` filename, used only as a TIE-BREAK in
/// selection — content wins first, so a family plan that regressed to an empty
/// parse can never out-rank a sibling that actually has the week's content.
fn is_family_plan_stem(stem: &str) -> bool {
    stem.to_ascii_lowercase().contains("family-plan")
}

/// How much real week content a parse yielded — dinners + workout sessions +
/// shopping items + calendar rows. Zero for a companion that carries none of the
/// plan sections. Mirrors the gateway's `planContentScore` (the engine's
/// `PlanDoc` has no `confirmations` domain, so that term is absent here).
pub fn plan_content_score(doc: &PlanDoc) -> usize {
    doc.meals.len()
        + doc.workouts.len()
        + doc.shopping.iter().map(|s| s.items.len()).sum::<usize>()
        + doc.calendar.len()
}

/// Extract the `YYYY-Wnn` week code from a filename stem like
/// `2026-W29-family-plan`. Requires a 4-digit year followed by `W` + digits, and
/// refuses a side-channel note ([`is_sidecar_stem`]).
fn week_code_from_stem(stem: &str) -> Option<String> {
    if is_sidecar_stem(stem) {
        return None;
    }
    let mut it = stem.splitn(3, '-');
    let year = it.next()?;
    let week = it.next()?;
    if year.len() == 4
        && year.chars().all(|c| c.is_ascii_digit())
        && (week.starts_with('W') || week.starts_with('w'))
        && week.len() >= 2
        && week[1..].chars().all(|c| c.is_ascii_digit())
    {
        Some(format!("{}-{}", year, week.to_ascii_uppercase()))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const W29: &str = include_str!("../../tests/fixtures/family_plan_w29.md");

    fn date(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    #[test]
    fn parses_week_range_and_status() {
        let doc = PlanDoc::parse("2026-W29", W29);
        assert_eq!(doc.start, Some(date(2026, 7, 13)));
        assert_eq!(doc.end, Some(date(2026, 7, 19)));
        assert_eq!(doc.status, "DRAFT");
    }

    /// The LIVE plan shape, byte-for-byte in its two load-bearing details: a
    /// MONTH-NAME range in the header, and full-weekday day cells.
    ///
    /// Both defeated the reader (2026-09-30). `find_iso_dates` wants a
    /// `YYYY-MM-DD` token, so `start`/`end` stayed `None` and `covers()` — the gate
    /// every plan reader asks — answered false for every plan this household has
    /// ever written; and `meal_on`'s dateless fallback compared a three-letter
    /// abbreviation against `"Monday"`, which can never be equal.
    const LIVE_SHAPE: &str = "# Casa Moretti — Weekly Plan\n\n\
**Week of Monday October 5 → Sunday October 11**\n\
**Status:** Draft\n\n\
## 1. Dinners (Nora → Bruno)\n\n\
| Day | Slot | Dish | Prep |\n|---|---|---|---|\n\
| Monday October 5 | Fish | Cod baked from frozen in tomato, olives and capers | ~30 min |\n\
| Wednesday October 7 | Red meat | Slow beef ragù with rigatoni | ~60 min |\n\
| Sunday October 11 | Fish — fresh | Miso-glazed salmon with sesame broccoli | ~30 min |\n";

    #[test]
    fn month_name_header_yields_the_week_range() {
        let doc = PlanDoc::parse("2026-W41", LIVE_SHAPE);
        assert_eq!(
            doc.start,
            Some(date(2026, 10, 5)),
            "Monday, from the header"
        );
        assert_eq!(doc.end, Some(date(2026, 10, 11)), "Sunday, from the header");
        assert!(doc.covers(date(2026, 10, 7)), "a Wednesday inside the week");
        assert!(!doc.covers(date(2026, 10, 12)), "the Monday after it");
        assert!(!doc.covers(date(2026, 10, 4)), "the Sunday before it");
    }

    /// The header parse needs its own teeth: with the ISO-week fallback in place, a
    /// test whose header range happens to EQUAL the filename's week passes even if the
    /// header branch never runs. Here the file is mis-named (`W40`, Mon 2026-09-28) and
    /// the header says Oct 5–11 (`W41`), so only a real header parse can produce the
    /// asserted dates — and the header must win, as it did before this change.
    #[test]
    fn month_name_header_wins_over_the_filename_week_code() {
        let doc = PlanDoc::parse("2026-W40", LIVE_SHAPE);
        assert_eq!(
            doc.start,
            Some(date(2026, 10, 5)),
            "header range, not W40's"
        );
        assert_eq!(doc.end, Some(date(2026, 10, 11)), "header range, not W40's");
    }

    #[test]
    fn month_name_day_cells_resolve_to_dates() {
        let doc = PlanDoc::parse("2026-W41", LIVE_SHAPE);
        assert_eq!(doc.meals.len(), 3);
        assert_eq!(doc.meals[0].weekday, "Monday");
        assert_eq!(doc.meals[0].date, Some(date(2026, 10, 5)));
        assert_eq!(doc.meals[2].date, Some(date(2026, 10, 11)));
    }

    /// The family-visible claim: "what's for dinner tonight" must name the dish the
    /// plan names, for a real date in the plan's week.
    #[test]
    fn meal_on_names_the_live_plan_dinner() {
        let doc = PlanDoc::parse("2026-W41", LIVE_SHAPE);
        assert_eq!(
            doc.meal_on(date(2026, 10, 7)).map(|m| m.dish.as_str()),
            Some("Slow beef ragù with rigatoni")
        );
        assert_eq!(
            doc.meal_on(date(2026, 10, 5)).map(|m| m.dish.as_str()),
            Some("Cod baked from frozen in tomato, olives and capers")
        );
        assert!(doc.meal_on(date(2026, 10, 8)).is_none(), "no Thursday row");
    }

    /// The weekday FALLBACK, isolated: a cell whose date will not resolve still has
    /// to match by name. This is the path that compared `"Mon"` for EQUALITY
    /// against `"Wednesday"`-style cells and so matched nothing, ever.
    #[test]
    fn meal_on_falls_back_to_the_full_weekday_name() {
        let body = "# Casa Moretti — Weekly Plan\n\n\
**Week of Monday October 5 → Sunday October 11**\n\n\
## 1. Dinners\n\n| Day | Slot | Dish | Prep |\n|---|---|---|---|\n\
| Wednesday | Fish | Weekday-only cell | ~20 min |\n";
        let doc = PlanDoc::parse("2026-W41", body);
        assert_eq!(
            doc.meals[0].date, None,
            "dateless by design, to force the fallback"
        );
        assert_eq!(doc.meals[0].weekday, "Wednesday");
        assert_eq!(
            doc.meal_on(date(2026, 10, 7)).map(|m| m.dish.as_str()),
            Some("Weekday-only cell"),
            "a full weekday name must match the three-letter code for the same day"
        );
    }

    /// The house's own planning job calls it "The week at a glance". Its appointments were not seen, and
    /// a helper who was asked said that the day is free.
    #[test]
    fn the_week_is_known_by_its_columns_whatever_it_is_called() {
        let plan = "# Family week\n\n**Week of Monday October 5 to Sunday October 11**\n\n\
                    ## 1. Dinners\n\n\
                    | Day | Kind | Dinner | Prep |\n|---|---|---|---|\n\
                    | Wednesday October 7 | Meat | Roast chicken | 90 min |\n\n\
                    ## 3. The week at a glance\n\n\
                    | Day | Time | What's on |\n|---|---|---|\n\
                    | Wednesday October 7 | 17:00 | Dentist |\n\
                    | Wednesday October 7 | all day | School closed |\n\n\
                    ## 4. Shopping\n\n- lemons\n";
        let doc = PlanDoc::parse("2026-W41", plan);
        let on = |day| -> Vec<_> {
            let events = doc.calendar_on(date(2026, 10, day));
            events
                .map(|e| (e.time.as_str(), e.event.as_str()))
                .collect()
        };
        assert_eq!(on(7), [("17:00", "Dentist"), ("all day", "School closed")]);
        assert_eq!(on(8), []);
        assert_eq!(
            doc.meal_on(date(2026, 10, 7)).unwrap().dish,
            "Roast chicken"
        );
    }

    /// The filename's ISO week is the fallback when the header names no range at all.
    #[test]
    fn header_less_plan_takes_its_range_from_the_week_code() {
        let doc = PlanDoc::parse("2026-W41", "# Casa Moretti\n\n**Status:** Draft\n");
        assert_eq!(doc.start, Some(date(2026, 10, 5)));
        assert_eq!(doc.end, Some(date(2026, 10, 11)));
    }

    /// A year-crossing week: `2026-W53` runs Mon 2026-12-28 → Sun 2027-01-03, so its
    /// December cell is 2026 and its January cell is 2027.
    #[test]
    fn a_year_boundary_week_resolves_into_the_next_year() {
        let body = "# Plan\n\n\
**Week of Monday December 28 → Sunday January 3**\n\n\
## 1. Dinners\n\n| Day | Slot | Dish | Prep |\n|---|---|---|---|\n\
| Monday December 28 | Fish | December fish | ~20 min |\n\
| Sunday January 3 | Fish | New-year fish | ~20 min |\n";
        let doc = PlanDoc::parse("2026-W53", body);
        assert_eq!(doc.start, Some(date(2026, 12, 28)));
        assert_eq!(doc.end, Some(date(2027, 1, 3)), "January belongs to 2027");
        assert_eq!(doc.meals[0].date, Some(date(2026, 12, 28)));
        assert_eq!(doc.meals[1].date, Some(date(2027, 1, 3)));
    }

    #[test]
    fn parses_live_dinners_heading_in_day_order() {
        assert!(
            W29.contains("## 1. Dinners ("),
            "canonical fixture must keep the live numbered Dinners heading"
        );
        let doc = PlanDoc::parse("2026-W29", W29);
        assert_eq!(doc.meals.len(), 7, "one dinner per day");
        assert_eq!(doc.meals[0].weekday, "Mon");
        assert_eq!(doc.meals[0].date, Some(date(2026, 7, 13)));
        assert_eq!(doc.meals[0].dish, "Chickpea & spinach curry, brown rice");
        assert_eq!(doc.meals[0].prep, "~35 min");
        assert_eq!(
            doc.meals[1].dish,
            "Baked salmon, roasted potatoes, green beans"
        );
    }

    #[test]
    fn legacy_meals_heading_remains_supported() {
        let legacy = W29
            .lines()
            .map(|line| {
                if line
                    .strip_prefix("## ")
                    .map(is_meals_section_heading)
                    .unwrap_or(false)
                {
                    "## 1. Meals"
                } else {
                    line
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let doc = PlanDoc::parse("2026-W29", &legacy);
        assert_eq!(doc.meals.len(), 7, "legacy Meals alias lost dinner rows");
        assert_eq!(doc.meals[0].dish, "Chickpea & spinach curry, brown rice");
    }

    #[test]
    fn meal_on_matches_by_date() {
        let doc = PlanDoc::parse("2026-W29", W29);
        let fri = doc.meal_on(date(2026, 7, 17)).expect("friday dinner");
        assert!(fri.dish.contains("beef"), "got {}", fri.dish);
        assert_eq!(fri.slot, "Red meat");
    }

    #[test]
    fn covers_only_its_own_week() {
        let doc = PlanDoc::parse("2026-W29", W29);
        assert!(doc.covers(date(2026, 7, 13)));
        assert!(doc.covers(date(2026, 7, 19)));
        assert!(!doc.covers(date(2026, 7, 12)), "the day before is W28");
        assert!(!doc.covers(date(2026, 7, 20)));
    }

    #[test]
    fn parses_shopping_sections_with_items() {
        let doc = PlanDoc::parse("2026-W29", W29);
        assert!(doc.shopping.len() >= 3, "at least three store sections");
        let fish = &doc.shopping[0];
        assert!(fish.heading.contains("Fishmonger"), "got {}", fish.heading);
        assert!(fish.items.iter().any(|i| i.contains("Salmon")));
        // A produce item lands in its own section, not the fish one.
        assert!(
            doc.shopping
                .iter()
                .any(|s| s.items.iter().any(|i| i.contains("Spinach")))
        );
    }

    #[test]
    fn parses_workouts_per_person() {
        let doc = PlanDoc::parse("2026-W29", W29);
        assert!(doc.workouts.iter().any(|w| w.person == "Theo"));
        assert!(doc.workouts.iter().any(|w| w.person == "Clara"));
        let theo_mon = doc
            .workouts
            .iter()
            .find(|w| w.person == "Theo" && w.weekday == "Mon")
            .expect("theo monday");
        assert!(theo_mon.session.contains("Lower"));
    }

    #[test]
    fn parses_calendar_events_including_reminder_row() {
        let doc = PlanDoc::parse("2026-W29", W29);
        assert!(doc.calendar.len() >= 10, "calendar rows parsed");
        // The reminder row is present with its time, event text, and source.
        let rem = doc
            .calendar
            .iter()
            .find(|e| e.event.contains("Reminder"))
            .expect("the ⏰ Reminder row");
        assert_eq!(rem.weekday, "Tue");
        assert_eq!(rem.date, Some(date(2026, 7, 14)));
        assert_eq!(rem.time, "19:30");
        assert!(rem.event.contains("Theo PT check-in"), "got {}", rem.event);
        assert_eq!(rem.source, "Otto");
        // A plain cook row is a calendar event too, but not a reminder.
        assert!(doc.calendar.iter().any(|e| e.event.contains("Cook:")));
    }

    #[test]
    fn a_plan_is_only_for_its_own_week() {
        let week = |code: &str, monday| PlanDoc {
            week_code: code.to_string(),
            start: Some(monday),
            end: Some(monday + chrono::Duration::days(6)),
            ..Default::default()
        };
        let plans = [
            week("2026-W28", date(2026, 7, 6)),
            week("2026-W30", date(2026, 7, 20)),
        ];
        let code = |day| plan_for(&plans, day).map(|p| p.week_code.as_str());
        assert_eq!(code(date(2026, 7, 6)), Some("2026-W28"));
        assert_eq!(code(date(2026, 7, 12)), Some("2026-W28"));
        assert_eq!(code(date(2026, 7, 22)), Some("2026-W30"));
        // Before the first plan, in the week between, and after the last one.
        for day in [date(2026, 7, 1), date(2026, 7, 15), date(2026, 8, 1)] {
            assert_eq!(code(day), None, "{day}");
        }
    }

    #[test]
    fn a_weekday_without_a_date_is_a_day_of_the_plans_own_week() {
        // Plans with and without dates in the day column: both are for July 13-19.
        for wednesday in ["Wed 07-15", "Wednesday"] {
            let doc = PlanDoc::parse(
                "2026-W29",
                &format!(
                    "# Plan\n\n\
                     ## 1. Dinners\n\n\
                     | Day | Slot type | Dinner | Prep |\n\
                     |-----|-----------|--------|------|\n\
                     | {wednesday} | Fish | Baked trout | ~25 min |\n\n\
                     ## 2. Workouts\n\n\
                     ### Dana\n\n\
                     | Day | Session |\n\
                     |-----|---------|\n\
                     | Wed | Easy run |\n\n\
                     ## 3. Calendar\n\n\
                     | Day | Time | Event | Source |\n\
                     |-----|------|-------|--------|\n\
                     | {wednesday} | 17:00 | Dentist | Otto |\n"
                ),
            );
            let on = |day| {
                (
                    doc.meal_on(day).map(|m| m.dish.as_str()),
                    doc.workouts_on(day).count(),
                    doc.calendar_on(day).count(),
                )
            };
            assert_eq!(
                on(date(2026, 7, 15)),
                (Some("Baked trout"), 1, 1),
                "{wednesday}: {doc:#?}"
            );
            for other_week in [date(2026, 7, 8), date(2026, 7, 22), date(2026, 12, 16)] {
                assert_eq!(on(other_week), (None, 0, 0), "{wednesday}, {other_week}");
            }
        }
    }

    #[test]
    fn week_code_from_stem_accepts_plan_files_only() {
        assert_eq!(
            week_code_from_stem("2026-W29-family-plan"),
            Some("2026-W29".to_string())
        );
        assert_eq!(week_code_from_stem("notes"), None);
        assert_eq!(week_code_from_stem("2026-garbage"), None);
    }

    // ── plan-file selection (task sidecar-is-not) ────────────────────────────
    //
    // A file under `plans/` whose name carries a week code is not automatically a
    // plan. `week-start-engine` closed the parked `-dinner-suggestions` note at
    // two points; the SAME corruption class was still open one lane over, in the
    // glob every other reader goes through: a review or a companion for the
    // current week came back as the plan of record with no meals in it.

    /// A plan with real content for a week — the plan of record.
    fn family_plan_md(week: &str, monday: &str, sunday: &str) -> String {
        format!(
            "# Household weekly plan · {week}\n\n\
             **Week of Monday {monday} → Sunday {sunday}**\n\
             **Status:** PUBLISHED\n\n\
             ## 1. Dinners\n\n\
             | Day | Slot type | Dinner | Prep |\n\
             |-----|-----------|--------|------|\n\
             | Mon 07-27 | Vegetarian | Miso aubergine noodles | ~30 min |\n\
             | Tue 07-28 | Fish | Baked trout | ~25 min |\n"
        )
    }

    /// THE INCIDENT SHAPE: an editorial review that MASQUERADES as a plan — a
    /// `## Dinners` section carrying prose and bullets, no meals table, and the
    /// week's date range in the header so it parses as "covering" the week.
    fn review_md(week: &str, monday: &str, sunday: &str) -> String {
        format!(
            "# Review of {week}\n\n\
             **Week of Monday {monday} → Sunday {sunday}**\n\n\
             ## Dinners\n\n\
             The fish night landed twice this week; worth moving one to Thursday.\n\
             - Tuesday felt rushed\n\
             - Nobody finished the lentils\n"
        )
    }

    fn write(root: &Path, name: &str, body: &str) {
        std::fs::write(root.join("plans").join(name), body).unwrap();
    }

    fn project() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("plans")).unwrap();
        dir
    }

    const MON: &str = "2026-07-27";
    const SUN: &str = "2026-08-02";

    #[test]
    fn a_review_never_becomes_the_plan_of_record() {
        let today = date(2026, 7, 28);

        // With the real plan present, the review must not be selected …
        let dir = project();
        write(
            dir.path(),
            "2026-W31-family-plan.md",
            &family_plan_md("2026-W31", MON, SUN),
        );
        write(
            dir.path(),
            "2026-W31-nora-review.md",
            &review_md("2026-W31", MON, SUN),
        );
        let plans = load_plans(dir.path());
        assert_eq!(plans.len(), 1, "one document per ISO week: {plans:#?}");
        let chosen = plan_for(&plans, today).expect("a plan of record");
        assert_eq!(chosen.week_code, "2026-W31");
        assert_eq!(
            chosen.meals.len(),
            2,
            "the family plan's dinners, not the review's prose"
        );

        // … and with NO plan on disk it must not become one either: the honest
        // answer is that this week has no plan, not a plan with zero meals.
        let bare = project();
        write(
            bare.path(),
            "2026-W31-nora-review.md",
            &review_md("2026-W31", MON, SUN),
        );
        assert!(
            load_plans(bare.path()).is_empty(),
            "a review is not a plan, even when it is the only file"
        );
    }

    /// THE NEGATIVE CONTROL. The test above passes trivially if the review simply
    /// never parsed as a plan — so pin the hazard itself: run the PRE-FIX glob
    /// (week code from the stem, nothing else) over the same directory and watch
    /// it hand back the review, covering the day, with zero dinners in it. That is
    /// the corruption `is_week_plan_candidate_stem` exists to prevent; if this
    /// control ever stops reproducing, the test above has stopped proving anything.
    #[test]
    fn the_pre_fix_glob_did_return_the_review_as_the_plan() {
        let dir = project();
        write(
            dir.path(),
            "2026-W31-nora-review.md",
            &review_md("2026-W31", MON, SUN),
        );

        let mut docs = Vec::new();
        for entry in std::fs::read_dir(dir.path().join("plans"))
            .unwrap()
            .flatten()
        {
            let path = entry.path();
            let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
            if let Some(week) = week_code_from_stem(stem) {
                docs.push(PlanDoc::parse(
                    &week,
                    &std::fs::read_to_string(&path).unwrap(),
                ));
            }
        }
        let stale = plan_for(&docs, date(2026, 7, 28)).expect("the pre-fix hazard");
        assert_eq!(stale.week_code, "2026-W31");
        assert!(
            stale.meals.is_empty(),
            "a plan of record with no dinners — the bug, reproduced"
        );
    }

    #[test]
    fn drafts_and_editorial_roles_are_not_loaded() {
        let dir = project();
        for name in [
            "2026-W31-family-plan.draft.md",
            "2026-W31-review.md",
            "2026-W31-otto-notes.md",
            "2026-W31-scratch.md",
            "2026-W31-wip.md",
            "2026-W31-summary.md",
            "2026-W31-check-in.md",
            "2026-W31-dinner-suggestions.md",
            "2026-W31-family-plan-review.md",
        ] {
            write(dir.path(), name, &family_plan_md("2026-W31", MON, SUN));
        }
        assert!(
            load_plans(dir.path()).is_empty(),
            "every excluded role, even when it parses as a rich plan"
        );

        // The canonical plan beside them is still found.
        write(
            dir.path(),
            "2026-W31-family-plan.md",
            &family_plan_md("2026-W31", MON, SUN),
        );
        let plans = load_plans(dir.path());
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].meals.len(), 2);
    }

    #[test]
    fn a_companion_contributes_but_never_outranks_the_family_plan() {
        let workouts = format!(
            "# Moving · 2026-W31\n\n**Week of Monday {MON} → Sunday {SUN}**\n\n\
             ## 2. Workouts\n\n\
             ### Theo\n\n\
             | Day | Session |\n|-----|---------|\n| Mon | Lower (strength) |\n"
        );

        // Alone (flow 35 — the family plan is momentarily lost): the companion
        // still represents its week, so its Moving content still renders.
        let alone = project();
        write(alone.path(), "2026-W31-mira-workouts.md", &workouts);
        let plans = load_plans(alone.path());
        assert_eq!(plans.len(), 1, "the companion is a candidate, not filtered");
        assert!(
            !plans[0].workouts.is_empty(),
            "and it contributes its section"
        );
        assert!(plans[0].meals.is_empty(), "honestly empty on dinners");

        // Beside the canonical plan: the plan wins, every time, regardless of
        // which file `read_dir` yields first or which was touched last.
        let both = project();
        write(both.path(), "2026-W31-mira-workouts.md", &workouts);
        write(
            both.path(),
            "2026-W31-family-plan.md",
            &family_plan_md("2026-W31", MON, SUN),
        );
        // Touch the companion so it is the NEWEST file — mtime must not decide.
        filetime_touch(&both.path().join("plans").join("2026-W31-mira-workouts.md"));
        let plans = load_plans(both.path());
        assert_eq!(plans.len(), 1, "one document per ISO week");
        assert_eq!(
            plans[0].meals.len(),
            2,
            "the richer canonical plan represents the week"
        );
    }

    /// Bump a file's mtime past its siblings without pulling in a new crate:
    /// rewrite it in place after a short pause.
    fn filetime_touch(path: &Path) {
        let body = std::fs::read_to_string(path).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(path, body).unwrap();
    }

    /// THE ANTI-DRIFT PIN. The gateway (`discoverPlanFiles` ∧
    /// `isWeekPlanCandidate`, claw3d-bridge/src/weekSource.mjs) and the engine
    /// answer the same question in two languages, in two repos that do not import
    /// each other — which is how the engine spent months without the rule at all.
    /// Both are now tested against ONE list; the gateway's half lives in
    /// claw3d-bridge/test/planCandidateParity.test.mjs.
    #[test]
    fn plan_candidate_fixtures_match_gateway_rule() {
        const FIXTURES: &str = include_str!("../../tests/fixtures/plan_file_candidates.json");
        let parsed: serde_json::Value = serde_json::from_str(FIXTURES).expect("fixture json");
        let rows = parsed["candidates"].as_array().expect("candidates array");
        assert!(rows.len() >= 20, "the list must stay comprehensive");
        for row in rows {
            let file = row["file"].as_str().unwrap();
            let want = row["candidate"].as_bool().unwrap();
            assert_eq!(
                is_week_plan_candidate_file(file),
                want,
                "{file}: {}",
                row["why"].as_str().unwrap_or("")
            );
        }
    }

    #[test]
    fn expand_weekday_maps_abbreviations() {
        assert_eq!(expand_weekday("Mon"), "Monday");
        assert_eq!(expand_weekday("sun"), "Sunday");
        assert_eq!(expand_weekday("Whatever"), "Whatever");
    }
}
