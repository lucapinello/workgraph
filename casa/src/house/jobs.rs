//! The house's recurring work.
//!
//! What the jobs are is written in `jobs.toml`, which ships with Casa: a running house cannot
//! overwrite its own instructions, and an update reaches every house. A household may move a job or
//! switch it off in its own `household.toml`. What happened to each job is in
//! `.wg/casa/jobs.json`.
//!
//! Each time a job is due it becomes ordinary WG tasks: a single one for a command, or one for each
//! helper who takes part. When those fail, that one run has failed and the job goes on. Nothing that
//! happens to a run can stop the job.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};
use chrono::{
    DateTime, Datelike, Days, Duration, NaiveDate, NaiveTime, TimeZone, Timelike, Utc, Weekday,
};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};
use worksgood::graph::{Status, WorkGraph};

use super::household::Household;
use super::tasks::{self, NewTask};
use super::wording::{self, Wording};
use super::{House, ONE_COMMAND, again, lock, read_state, run_within, update_state};
use crate::notify::ownership::{Domain, OwnerMap};

/// One recurring job. Times are the house's own local time.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Job {
    pub id: String,
    pub title: String,
    #[serde(deserialize_with = "clock")]
    pub at: NaiveTime,
    /// Every day when empty.
    #[serde(default)]
    pub days: Vec<Weekday>,
    /// A fixed command. No AI takes part, so it cannot be stopped by one.
    pub run: Option<String>,
    /// Work for the helpers, one task each.
    #[serde(default, rename = "step")]
    pub steps: Vec<Step>,
    /// A command that says whether the work is there already: it returns 0 when it is, 1 when it is
    /// not, and anything else when it cannot tell. It is asked before a run and again at the end.
    pub unless: Option<String>,
    pub model: Option<String>,
    /// How late it is still worth doing: nobody wants "how was dinner?" at noon.
    pub late_ok_hours: u32,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub off: bool,
    /// The family has no use for hearing about it.
    #[serde(default)]
    pub quiet: bool,
}

/// One helper's part in a job. The words can contain what [`Wording`] knows.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Step {
    pub id: String,
    /// Whose work it is, by kind, because every house has its own helpers.
    #[serde(deserialize_with = "kind")]
    pub whose: Domain,
    pub title: String,
    pub details: String,
    /// The steps before it. It is told how they ended.
    #[serde(default)]
    pub after: Vec<String>,
    /// Left out in a house where nobody does this kind of work, instead of falling to whoever
    /// speaks for the house.
    #[serde(default)]
    pub optional: bool,
}

fn kind<'de, D: Deserializer<'de>>(d: D) -> Result<Domain, D::Error> {
    let text = String::deserialize(d)?;
    Domain::from_slug(&text)
        .ok_or_else(|| serde::de::Error::custom(format!("{text:?} is no kind of work")))
}

fn clock<'de, D: Deserializer<'de>>(d: D) -> Result<NaiveTime, D::Error> {
    let text = String::deserialize(d)?;
    NaiveTime::parse_from_str(&text, "%H:%M")
        .map_err(|_| serde::de::Error::custom(format!("{text:?} is not a time like \"20:00\"")))
}

/// `jobs.toml` as this household wants it.
#[derive(Debug, Clone)]
pub struct Jobs {
    pub file: PathBuf,
    pub list: Vec<Job>,
    /// What a helper does with an answer from the family that no task was waiting for.
    on_answer: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    on_answer: String,
    job: Vec<Job>,
}

/// What a household may change about a job.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Change {
    #[serde(default, deserialize_with = "maybe_clock")]
    at: Option<NaiveTime>,
    days: Option<Vec<Weekday>>,
    off: Option<bool>,
}

fn maybe_clock<'de, D: Deserializer<'de>>(d: D) -> Result<Option<NaiveTime>, D::Error> {
    clock(d).map(Some)
}

impl Jobs {
    /// The list this house uses: the one given, or `$CASA_JOBS`, or the one in the house folder.
    pub fn file(house: &House, given: Option<PathBuf>) -> PathBuf {
        let given = given.or_else(|| std::env::var_os("CASA_JOBS").map(Into::into));
        given.unwrap_or_else(|| house.root.join("jobs.toml"))
    }

    pub fn load(house: &House, file: &Path) -> Result<Self> {
        let file = file
            .canonicalize()
            .with_context(|| format!("{} is missing", file.display()))?;
        let text = std::fs::read_to_string(&file)?;
        let mistake = || format!("{} has a mistake", file.display());
        let File {
            on_answer,
            job: mut list,
        } = toml::from_str(&text).with_context(mistake)?;
        wording::check(&on_answer).context("on_answer")?;
        for job in &list {
            job.check().with_context(|| format!("job {:?}", job.id))?;
        }
        let own = Household::load(&house.root)?;
        // Ignoring it would look exactly like a setting that works.
        ensure!(
            own.household.planning.is_none(),
            "[household.planning] in household.toml is now [jobs.weekly-plan-sunday], with a local \
             time: at = \"15:00\", days = [\"fri\"]"
        );
        for (id, change) in own.jobs {
            let Some(job) = list.iter_mut().find(|j| j.id == id) else {
                bail!("household.toml changes a job {id:?} that does not exist");
            };
            job.at = change.at.unwrap_or(job.at);
            job.days = change.days.unwrap_or_else(|| job.days.clone());
            job.off = change.off.unwrap_or(job.off);
        }
        Ok(Self {
            file,
            list,
            on_answer,
        })
    }

    pub fn find(&self, id: &str) -> Result<&Job> {
        let job = self.list.iter().find(|j| j.id == id);
        job.with_context(|| {
            let known: Vec<_> = self.list.iter().map(|j| j.id.as_str()).collect();
            format!("there is no job {id:?}; there are {}", known.join(", "))
        })
    }

    pub fn on_answer(&self, house: &House, day: NaiveDate) -> Result<String> {
        Wording::new(house, self.code(), day)?.fill(&self.on_answer)
    }

    /// Where Casa's own files are, which is not always the house folder.
    fn code(&self) -> &Path {
        self.file.parent().unwrap_or(Path::new("."))
    }
}

impl Job {
    /// Better to hear about a slip when the house starts than on the day of the job.
    fn check(&self) -> Result<()> {
        ensure!(
            self.run.is_some() == self.steps.is_empty(),
            "needs either `run` or steps"
        );
        wording::check(self.unless.as_deref().unwrap_or_default()).context("`unless`")?;
        let mut before: Vec<&str> = vec![];
        for step in &self.steps {
            let missing = step.after.iter().find(|a| !before.contains(&a.as_str()));
            ensure!(
                missing.is_none() && !before.contains(&step.id.as_str()),
                "step {:?} must have an id of its own and come after the ones it waits for",
                step.id
            );
            wording::check(&step.title)?;
            wording::check(&step.details).with_context(|| format!("step {:?}", step.id))?;
            before.push(&step.id);
        }
        Ok(())
    }

    /// The latest time, up to now, at which this should have run.
    pub fn last_due<Tz: TimeZone>(&self, now: &DateTime<Tz>) -> DateTime<Tz> {
        let found = (0..8).find_map(|back| {
            let day = now.date_naive() - Days::new(back);
            self.on(&now.timezone(), day).filter(|t| t <= now)
        });
        found.unwrap_or_else(|| now.clone())
    }

    pub fn next_due<Tz: TimeZone>(&self, now: &DateTime<Tz>) -> DateTime<Tz> {
        let found = (0..9).find_map(|ahead| {
            let day = now.date_naive() + Days::new(ahead);
            self.on(&now.timezone(), day).filter(|t| t > now)
        });
        found.unwrap_or_else(|| now.clone())
    }

    fn on<Tz: TimeZone>(&self, tz: &Tz, day: NaiveDate) -> Option<DateTime<Tz>> {
        if !self.days.is_empty() && !self.days.contains(&day.weekday()) {
            return None;
        }
        // When the clocks go forward an hour of the night is missing. The next one stands in.
        let time = day.and_time(self.at);
        let pick = |t| tz.from_local_datetime(&t).earliest();
        pick(time).or_else(|| pick(time + Duration::hours(1)))
    }

    fn late_ok(&self) -> Duration {
        Duration::hours(self.late_ok_hours.into())
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Last {
    #[default]
    Never,
    Running,
    Done,
    /// There was nothing to do.
    NotNeeded,
    /// The house was not up in time.
    Missed,
    Failed,
}

/// What happened to one job.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Record {
    /// The last due time that has been dealt with, one way or another.
    pub settled: Option<DateTime<Utc>>,
    #[serde(default)]
    pub last: Last,
    pub started: Option<DateTime<Utc>>,
    /// The day the last run is for. It may well end on another one.
    #[serde(default)]
    pub day: Option<NaiveDate>,
    /// What the last run consists of.
    #[serde(default)]
    pub tasks: Vec<String>,
    #[serde(default)]
    pub paused: bool,
    /// Why the last run failed, in the run's own words.
    #[serde(default)]
    pub note: String,
}

type Book = BTreeMap<String, Record>;

/// How a run stands.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Run {
    /// Somebody is at it right now.
    working: bool,
    /// A part failed and will not be tried again (see [`super::again`]).
    failed: bool,
    /// Nothing is left to do.
    ended: bool,
}

impl Run {
    fn of(house: &House, graph: &WorkGraph, tasks: &[String]) -> Result<Self> {
        let mut run = Run {
            ended: true,
            ..Run::default()
        };
        for id in tasks {
            let status = graph.get_task(id).map(|t| t.status);
            // Somebody may also have cancelled it, or cleared it away. Their decision stands.
            run.ended &= matches!(status, None | Some(Status::Done | Status::Abandoned));
            run.working |= status == Some(Status::InProgress);
            run.failed |= matches!(status, Some(Status::Failed | Status::Incomplete))
                && again::is_over(house, id)?;
        }
        Ok(run)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Move {
    Nothing,
    /// Not worth doing any more, or not wanted.
    Pass(Last),
    Start,
    Finish(Last),
}

impl Record {
    /// What to do about a job now. `run` is how its last run stands.
    fn next_move<Tz: TimeZone>(&self, job: &Job, now: &DateTime<Tz>, run: Run) -> Move {
        let due = job.last_due(now).to_utc();
        let Some(settled) = self.settled else {
            // A new house, or a new job. It starts with the next one, not with the past.
            return Move::Pass(self.last);
        };
        if due > settled {
            if self.paused || job.off {
                Move::Pass(self.last)
            } else if now.to_utc() - due > job.late_ok() {
                Move::Pass(Last::Missed)
            } else if run.working {
                // Two helpers at the same work would undo each other's.
                Move::Nothing
            } else {
                // Whatever is left of the run before it has had its time.
                Move::Start
            }
        } else if self.last != Last::Running {
            Move::Nothing
        } else if run.failed {
            Move::Finish(Last::Failed)
        } else if run.ended {
            Move::Finish(Last::Done)
        } else {
            Move::Nothing
        }
    }
}

const FILE: &str = "jobs.json";

/// Held while a job is started by hand, and by the keeper while it looks at the jobs.
const BY_HAND: &str = "run-a-job.lock";

/// One pass over all the jobs. Adds to `news` what the owner should be told.
pub fn tick<Tz: TimeZone>(
    house: &House,
    jobs: &Jobs,
    now: &DateTime<Tz>,
    news: &mut Vec<String>,
) -> Result<()> {
    // Not while somebody starts a job by hand ([`run_now`]). Between giving the old run up and
    // writing the new one down, the old one looks finished; and in a task list read before that,
    // the new one looks cleared away. The keeper comes as soon as the task list changes, which is
    // right then: it told the owner that the job had not worked, and wrote that over the new run.
    // It looks again in a moment.
    let Some(_not_meanwhile) = lock(&house.state(BY_HAND), false)? else {
        return Ok(());
    };
    let graph = house.graph()?;
    let mut trouble = vec![];
    for job in &jobs.list {
        // One job that cannot start must not keep the others from starting.
        if let Err(e) = tick_one(house, jobs, job, &graph, now, news) {
            trouble.push(format!("{}: {e:#}", job.id));
        }
    }
    ensure!(trouble.is_empty(), "{}", trouble.join("; "));
    Ok(())
}

fn tick_one<Tz: TimeZone>(
    house: &House,
    jobs: &Jobs,
    job: &Job,
    graph: &WorkGraph,
    now: &DateTime<Tz>,
    news: &mut Vec<String>,
) -> Result<()> {
    let mut book: Book = read_state(&house.state(FILE))?;
    let mut r = book.remove(&job.id).unwrap_or_default();
    let run = Run::of(house, graph, &r.tasks)?;
    let due = job.last_due(now);
    match r.next_move(job, now, run) {
        Move::Nothing => return Ok(()),
        Move::Pass(last) => {
            r.last = last;
            r.settled = Some(due.to_utc());
        }
        Move::Start => {
            make_way(house, &r.tasks)?;
            r = Record {
                settled: Some(due.to_utc()),
                last: Last::NotNeeded,
                started: r.started,
                ..Record::default()
            };
            let day = due.date_naive();
            if !is_there(house, jobs, job, day)? {
                let until = due.to_utc() + job.late_ok();
                r.tasks = mint(house, jobs, job, &format!("{}-{day}", job.id), day, until)?;
                r.started = Some(now.to_utc());
                r.day = Some(day);
                r.last = Last::Running;
            }
        }
        Move::Finish(Last::Done)
            if job.unless.is_some()
                && !is_there(house, jobs, job, r.day.unwrap_or(due.date_naive()))? =>
        {
            // Everybody said they were done. What counts is what the family finds.
            r.last = Last::Failed;
            r.note = "Everybody finished, but the result is not there.".into();
            news.push(format!(
                "This didn't work: {}. {} To try again: casa jobs run {}",
                job.title, r.note, job.id
            ));
        }
        Move::Finish(last) => {
            r.last = last;
            let failed = r.tasks.iter().filter_map(|id| graph.get_task(id));
            let failed = failed.filter(|t| matches!(t.status, Status::Failed | Status::Incomplete));
            r.note = failed
                .map(|t| again::last_words(house, t))
                .collect::<Vec<_>>()
                .join("\n");
        }
    }
    update_state(&house.state(FILE), |b: &mut Book| {
        // Pausing happens from outside while this runs; it wins.
        let paused = b.get(&job.id).is_some_and(|r| r.paused);
        b.insert(job.id.clone(), Record { paused, ..r });
    })
}

/// Ask the job's own check whether the work of that day is there already.
fn is_there(house: &House, jobs: &Jobs, job: &Job, day: NaiveDate) -> Result<bool> {
    let Some(check) = &job.unless else {
        return Ok(false);
    };
    let check = Wording::new(house, jobs.code(), day)?.fill(check)?;
    match run_within(&mut shell(house, jobs, &check), ONE_COMMAND)? {
        (Some(0), ..) => Ok(true),
        (Some(1), ..) => Ok(false),
        (_, said, _) => bail!("could not tell whether it is done: {}", said.trim()),
    }
}

/// A new run takes the place of this one: no more attempts, and what has not started never will.
fn make_way(house: &House, tasks: &[String]) -> Result<()> {
    let graph = house.graph()?;
    for id in tasks {
        again::let_go(house, id)?;
        if graph.get_task(id).is_some_and(|t| !t.status.is_terminal()) {
            house.wg(&["abandon", id, "--reason", "a newer run took its place"])?;
        }
    }
    Ok(())
}

/// One of the jobs' commands, ready to run in the house folder.
fn shell(house: &House, jobs: &Jobs, command: &str) -> Command {
    let mut sh = Command::new("sh");
    sh.args(["-c", &format!("exec 2>&1\n{command}")])
        .current_dir(&house.root)
        .env("CASA_CODE", jobs.code())
        .env("CASA_ROOT", &house.root);
    sh
}

/// Create the tasks of one run, or finish creating them if we were interrupted. `day` is the day
/// it is for.
fn mint(
    house: &House,
    jobs: &Jobs,
    job: &Job,
    run: &str,
    day: NaiveDate,
    until: DateTime<Utc>,
) -> Result<Vec<String>> {
    let mut tasks = vec![];
    if job.run.is_some() {
        tasks.push(NewTask {
            id: Some(run.into()),
            title: job.title.clone(),
            details: job.title.clone(),
            run: Some(exec_line(jobs, job)?),
            ..NewTask::default()
        });
    } else {
        let words = Wording::new(house, jobs.code(), day)?;
        let roster = OwnerMap::load(&house.root);
        let wanted = |s: &&Step| !s.optional || roster.owner_for_domain(s.whose).is_some();
        let steps: Vec<_> = job.steps.iter().filter(wanted).collect();
        for step in &steps {
            let after = step.after.iter();
            let after = after.filter(|a| steps.iter().any(|s| s.id == **a));
            tasks.push(NewTask {
                id: Some(format!("{run}-{}", step.id)),
                title: words.fill(&step.title)?,
                details: words.fill(&step.details)?,
                after: after.map(|a| format!("{run}-{a}")).collect(),
                whose: wording::helper(house, step.whose),
                ..NewTask::default()
            });
        }
    }
    for task in &mut tasks {
        task.until = Some(until);
        task.model.clone_from(&job.model);
        task.tags.clone_from(&job.tags);
        task.tags.push(format!("casa:job={}", job.id));
    }
    tasks::create(house, &tasks)
}

/// WG runs this line. It leads straight back here, to [`exec`].
fn exec_line(jobs: &Jobs, job: &Job) -> Result<String> {
    let quote = |p: &Path| format!("'{}'", p.display().to_string().replace('\'', r"'\''"));
    Ok(format!(
        "{} jobs --file {} exec {}",
        quote(&std::env::current_exe()?),
        quote(&jobs.file),
        job.id
    ))
}

/// Run a job's command inside its task. What it prints becomes the task's report.
pub fn exec(house: &House, jobs: &Jobs, id: &str) -> Result<i32> {
    let job = jobs.find(id)?;
    let command = job.run.as_deref().context("this job is for a helper")?;
    let out = shell(house, jobs, command).output()?;
    let said = String::from_utf8_lossy(&out.stdout);
    print!("{said}");
    if let Ok(task) = std::env::var("WG_TASK_ID") {
        let report = tasks::report(house, &task);
        let said = if said.trim().is_empty() {
            "Done; nothing to report.\n"
        } else {
            &said
        };
        worksgood::atomic_file::write_atomic(&report, said)?;
        house.wg(&["artifact", &task, &report.display().to_string()])?;
    }
    Ok(out.status.code().unwrap_or(1))
}

/// Hold a job, or let it go on. Going on starts with the next due time.
pub fn set_paused(house: &House, job: &Job, paused: bool) -> Result<()> {
    ensure!(
        paused || !job.off,
        "{:?} is switched off for good: take `off = true` out of [jobs.{}] in household.toml",
        job.title,
        job.id,
    );
    update_state(&house.state(FILE), |b: &mut Book| {
        b.entry(job.id.clone()).or_default().paused = paused;
    })
}

/// Do a job now, whatever its time. Returns the tasks it became.
pub fn run_now<Tz: TimeZone>(
    house: &House,
    jobs: &Jobs,
    job: &Job,
    now: &DateTime<Tz>,
) -> Result<Vec<String>> {
    // Asked for twice at once, the second one finds what the first one made, and takes its place.
    // And the keeper does not judge the job meanwhile, see [`tick`].
    let _one_at_a_time = lock(&house.state(BY_HAND), true)?;
    let mut book: Book = read_state(&house.state(FILE))?;
    let before = book.remove(&job.id).unwrap_or_default().tasks;
    let run = Run::of(house, &house.graph()?, &before)?;
    ensure!(!run.working, "{:?} is being done right now", job.title);
    make_way(house, &before)?;
    let day = now.date_naive();
    let stamp = format!("{}-{day}-{}", job.id, now.time().format("%H%M%S"));
    let graph = house.graph()?;
    let ids: Vec<_> = graph.tasks().map(|t| t.id.as_str()).collect();
    let id = unused(&stamp, &ids);
    let tasks = mint(house, jobs, job, &id, day, now.to_utc() + job.late_ok())?;
    update_state(&house.state(FILE), |b: &mut Book| {
        let r = b.entry(job.id.clone()).or_default();
        r.last = Last::Running;
        r.started = Some(now.to_utc());
        r.day = Some(day);
        r.tasks.clone_from(&tasks);
        r.note.clear();
        r.paused = false;
    })?;
    Ok(tasks)
}

/// A name for a run that no task has yet. Asked for twice within a second, the second run would
/// otherwise be handed the steps that the first one has just given up, and nothing would be done.
fn unused(stamp: &str, ids: &[&str]) -> String {
    let taken = |run: &str| {
        let of_it = |id: &&str| {
            id.strip_prefix(run)
                .is_some_and(|more| more.is_empty() || more.starts_with('-'))
        };
        ids.iter().any(of_it)
    };
    let numbered = (2..).map(|n| format!("{stamp}-{n}"));
    let mut names = std::iter::once(stamp.to_string()).chain(numbered);
    names
        .find(|run| !taken(run))
        .expect("the numbers do not end")
}

/// Every job and how it stands, in the shape `wg cron --json` has, which Casa's screens read.
pub fn list<Tz: TimeZone>(house: &House, jobs: &Jobs, now: &DateTime<Tz>) -> Result<Vec<Value>> {
    let mut book: Book = read_state(&house.state(FILE))?;
    Ok(jobs
        .list
        .iter()
        .map(|job| {
            let r = book.remove(&job.id).unwrap_or_default();
            let paused = r.paused || job.off;
            let next = job.next_due(now).to_utc();
            let days: Vec<_> = job.days.iter().map(Weekday::to_string).collect();
            let field = if days.is_empty() {
                "*".into()
            } else {
                days.join(",").to_uppercase()
            };
            json!({
                "id": job.id,
                "title": job.title,
                // The job itself cannot fail; how its last run went is in `last_run`.
                "status": if r.last == Last::Running { "in-progress" } else { "open" },
                "cron_schedule": format!("0 {} {} * * {field}", job.at.minute(), job.at.hour()),
                "weekdays": job.days.iter().map(|d| long_name(*d)).collect::<Vec<_>>(),
                "time_local": job.at.format("%H:%M").to_string(),
                "time_utc": next.format("%H:%M").to_string(),
                "next_cron_fire": (!paused).then(|| next.to_rfc3339()),
                "last_cron_fire": r.started.map(|t| t.to_rfc3339()),
                "last_run": r.last,
                "last_tasks": r.tasks,
                "failure_reason": r.note,
                "missed_fires": 0,
                "overdue_secs": 0,
                "paused": paused,
                // The household does without it. Nothing is wrong with it, and nobody can resume it
                // from a screen.
                "off": job.off,
                "quiet": job.quiet,
                "will_not_fire": false,
                "blocking_state": "",
            })
        })
        .collect())
}

/// When each job that concerns the family runs next, and what it is called.
pub fn upcoming(house: &House, now: DateTime<Utc>) -> Result<Vec<(DateTime<Utc>, String)>> {
    let jobs = Jobs::load(house, &Jobs::file(house, None))?;
    let book: Book = read_state(&house.state(FILE))?;
    let held = |job: &Job| job.off || book.get(&job.id).is_some_and(|r| r.paused);
    let shown = jobs.list.iter().filter(|job| !job.quiet && !held(job));
    let now = now.with_timezone(&chrono::Local);
    Ok(shown
        .map(|job| (job.next_due(&now).to_utc(), job.title.clone()))
        .collect())
}

fn long_name(day: Weekday) -> &'static str {
    match day {
        Weekday::Mon => "Monday",
        Weekday::Tue => "Tuesday",
        Weekday::Wed => "Wednesday",
        Weekday::Thu => "Thursday",
        Weekday::Fri => "Friday",
        Weekday::Sat => "Saturday",
        Weekday::Sun => "Sunday",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;

    fn job(at: &str, days: &[Weekday], late_ok_hours: u32) -> Job {
        Job {
            id: "j".into(),
            title: "A job".into(),
            at: NaiveTime::parse_from_str(at, "%H:%M").unwrap(),
            days: days.to_vec(),
            run: Some("true".into()),
            steps: vec![],
            unless: None,
            model: None,
            late_ok_hours,
            tags: vec![],
            off: false,
            quiet: false,
        }
    }

    fn t(s: &str) -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339(s).unwrap()
    }

    #[test]
    fn a_run_by_hand_gets_a_name_that_no_task_has() {
        let stamp = "plan-2026-12-18-150000";
        assert_eq!(unused(stamp, &[]), stamp);
        assert_eq!(
            unused(stamp, &["plan-2026-12-18-1500001", "plan-2026-12-18"]),
            stamp
        );
        // Once more within the same second: the steps of the first run, or a job that is one task.
        assert_eq!(
            unused(stamp, &["plan-2026-12-18-150000-dinners"]),
            format!("{stamp}-2")
        );
        assert_eq!(unused(stamp, &[stamp]), format!("{stamp}-2"));
        let twice = [
            "plan-2026-12-18-150000-dinners",
            "plan-2026-12-18-150000-2-dinners",
        ];
        assert_eq!(unused(stamp, &twice), format!("{stamp}-3"));
    }

    const WORKING: Run = Run {
        working: true,
        failed: false,
        ended: false,
    };
    const FAILED: Run = Run {
        working: false,
        failed: true,
        ended: false,
    };
    const ENDED: Run = Run {
        working: false,
        failed: false,
        ended: true,
    };
    /// Neither: it waits its turn, or for another attempt.
    const STANDING: Run = Run {
        working: false,
        failed: false,
        ended: false,
    };

    /// A job that was settled at `settled` and is now in state `last`.
    fn rec(settled: &str, last: Last) -> Record {
        Record {
            settled: Some(t(settled).to_utc()),
            last,
            ..Record::default()
        }
    }

    #[test]
    fn due_times_follow_the_local_clock_and_the_days() {
        let dinner = job("20:00", &[], 3);
        let now = t("2026-12-15T19:59:00-05:00");
        assert_eq!(dinner.last_due(&now), t("2026-12-14T20:00:00-05:00"));
        assert_eq!(dinner.next_due(&now), t("2026-12-15T20:00:00-05:00"));
        let exactly = t("2026-12-15T20:00:00-05:00");
        assert_eq!(dinner.last_due(&exactly), exactly);

        let plan = job("15:00", &[Weekday::Fri], 40);
        assert_eq!(plan.last_due(&now), t("2026-12-11T15:00:00-05:00"));
        assert_eq!(plan.next_due(&now), t("2026-12-18T15:00:00-05:00"));
        let friday = t("2026-12-18T15:00:00-05:00");
        assert_eq!(plan.next_due(&friday), t("2026-12-25T15:00:00-05:00"));
    }

    #[test]
    fn a_new_job_starts_with_the_next_time_and_not_with_the_past() {
        let now = t("2026-12-15T21:00:00-05:00");
        let next = Record::default().next_move(&job("20:00", &[], 3), &now, ENDED);
        assert_eq!(next, Move::Pass(Last::Never));
    }

    #[test]
    fn a_late_job_runs_only_while_it_still_makes_sense() {
        let dinner = job("20:00", &[], 3);
        let r = rec("2026-12-14T20:00:00-05:00", Last::Done);
        let next = |now| r.next_move(&dinner, &t(now), ENDED);
        assert_eq!(next("2026-12-15T19:00:00-05:00"), Move::Nothing);
        assert_eq!(next("2026-12-15T20:00:05-05:00"), Move::Start);
        assert_eq!(next("2026-12-15T22:59:00-05:00"), Move::Start);
        // The house comes back ten days later, at lunchtime.
        assert_eq!(next("2026-12-25T12:58:00-05:00"), Move::Pass(Last::Missed));
    }

    #[test]
    fn a_run_that_fails_for_good_does_not_stop_the_job() {
        let j = job("20:00", &[], 24);
        let mut r = rec("2026-12-15T20:00:00-05:00", Last::Running);
        let now = t("2026-12-15T20:01:00-05:00");
        assert_eq!(r.next_move(&j, &now, STANDING), Move::Nothing);
        assert_eq!(r.next_move(&j, &now, FAILED), Move::Finish(Last::Failed));
        r.last = Last::Failed;
        assert_eq!(r.next_move(&j, &now, FAILED), Move::Nothing);
        let tomorrow = t("2026-12-16T20:00:00-05:00");
        assert_eq!(r.next_move(&j, &tomorrow, FAILED), Move::Start);
    }

    #[test]
    fn a_run_waits_only_for_what_somebody_is_working_on() {
        let dinner = job("20:00", &[], 3);
        let r = rec("2026-12-14T20:00:00-05:00", Last::Running);
        let next = |now, run| r.next_move(&dinner, &t(now), run);
        assert_eq!(next("2026-12-15T20:00:05-05:00", WORKING), Move::Nothing);
        assert_eq!(next("2026-12-15T20:30:00-05:00", ENDED), Move::Start);
        // A part that will never start must not hold up the job for ever.
        assert_eq!(next("2026-12-15T20:30:00-05:00", STANDING), Move::Start);
        let too_late = next("2026-12-15T23:30:00-05:00", WORKING);
        assert_eq!(too_late, Move::Pass(Last::Missed));
    }

    #[test]
    fn a_run_ends_with_its_last_task() {
        let (_d, house, _) = house(DIGEST, "");
        let mut graph = WorkGraph::new();
        for (id, status) in [
            ("done", Status::Done),
            ("cancelled", Status::Abandoned),
            ("next", Status::Open),
            ("now", Status::InProgress),
            ("broke-off", Status::Failed),
            ("given-up", Status::Failed),
        ] {
            let id = id.into();
            let task = worksgood::graph::Task {
                id,
                status,
                ..Default::default()
            };
            graph.add_node(worksgood::graph::Node::Task(task));
        }
        again::let_go(&house, "given-up").unwrap();
        let of = |ids: &[&str]| {
            let ids: Vec<_> = ids.iter().map(ToString::to_string).collect();
            Run::of(&house, &graph, &ids).unwrap()
        };
        // A cancelled one, or one that was cleared away, is not brought back.
        assert_eq!(of(&["done", "cancelled", "cleared-away"]), ENDED);
        assert_eq!(of(&["done", "next"]), STANDING);
        assert_eq!(of(&["done", "now", "next"]), WORKING);
        assert_eq!(of(&["broke-off", "next"]), STANDING, "it may still work");
        assert_eq!(of(&["given-up", "next"]), FAILED);
    }

    /// What `casa jobs run` does first is give the run before up. Then all of that run is over
    /// and nothing of the new one is written down yet.
    #[test]
    fn a_job_is_not_judged_while_somebody_starts_it_by_hand() {
        let (_dir, house, jobs) = house(DIGEST, "");
        let jobs = jobs.unwrap();
        let other = r#"{"kind":"task","id":".other","title":"Other","status":"open"}"#;
        std::fs::write(house.wg.join("graph.jsonl"), format!("{other}\n")).unwrap();
        let now = t("2026-12-15T12:00:00-05:00");
        let due = jobs.find("digest").unwrap().last_due(&now).to_utc();
        update_state(&house.state(FILE), |b: &mut Book| {
            let run = Record {
                tasks: vec!["digest-2026-12-15-083000".into()], // given up and cleared away
                ..rec(&due.to_rfc3339(), Last::Running)
            };
            b.insert("digest".into(), run);
        })
        .unwrap();
        let last = || read_state::<Book>(&house.state(FILE)).unwrap()["digest"].last;
        let mut news = vec![];

        let by_hand = lock(&house.state(BY_HAND), true).unwrap();
        tick(&house, &jobs, &now, &mut news).unwrap();
        assert_eq!(last(), Last::Running, "judged in the middle of it");
        drop(by_hand);
        tick(&house, &jobs, &now, &mut news).unwrap();
        assert_eq!(
            last(),
            Last::Done,
            "and afterwards the keeper looks as ever"
        );
    }

    /// The other half: starting a job by hand waits for that same lock, so it holds it from before
    /// the old run is given up until the new one is written down.
    #[test]
    fn starting_a_job_by_hand_waits_for_what_the_keeper_asks_for() {
        let (_dir, house, jobs) = house(DIGEST, "");
        let jobs = jobs.unwrap();
        let job = jobs.find("digest").unwrap();
        let now = t("2026-12-15T12:00:00-05:00");
        // What it reads first once it may go on. It stops there, and needs no WG for that.
        std::fs::create_dir_all(house.state(FILE).parent().unwrap()).unwrap();
        std::fs::write(house.state(FILE), "not a book").unwrap();

        let held = lock(&house.state(BY_HAND), true).unwrap();
        std::thread::scope(|s| {
            let start = s.spawn(|| run_now(&house, &jobs, job, &now));
            std::thread::sleep(std::time::Duration::from_millis(300));
            assert!(!start.is_finished(), "it did not wait");
            drop(held);
            assert!(start.join().unwrap().is_err(), "and then it goes on");
        });
    }

    #[test]
    fn a_held_job_does_not_run_and_does_not_catch_up_when_it_goes_on() {
        let dinner = job("20:00", &[], 3);
        let mut r = rec("2026-12-14T20:00:00-05:00", Last::Done);
        r.paused = true;
        let now = t("2026-12-15T20:00:05-05:00");
        let next = r.next_move(&dinner, &now, ENDED);
        assert_eq!(next, Move::Pass(Last::Done));
        r.settled = Some(dinner.last_due(&now).to_utc());
        r.paused = false;
        assert_eq!(r.next_move(&dinner, &now, ENDED), Move::Nothing);
    }

    fn house(jobs: &str, household: &str) -> (tempfile::TempDir, House, Result<Jobs>) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".wg")).unwrap();
        std::fs::write(dir.path().join("jobs.toml"), jobs).unwrap();
        std::fs::write(dir.path().join("household.toml"), household).unwrap();
        let house = House::new(&dir.path().join(".wg")).unwrap();
        let loaded = Jobs::load(&house, &dir.path().join("jobs.toml"));
        (dir, house, loaded)
    }

    const DIGEST: &str = "on_answer='Do it.'\n[[job]]\nid='digest'\ntitle='Morning'\nat='08:30'\nrun='true'\n\
                          late_ok_hours=3\n";

    const STEP: &str = "[[job.step]]\nid='choose'\nwhose='meal-planning'\ntitle='Choose'\n\
                        details='Choose for {{family}}.'\n";
    const PLAN: &str = "on_answer='Do it.'\n[[job]]\nid='plan'\ntitle='Plan'\nat='15:00'\n\
                        late_ok_hours=40\n[[job.step]]\nid='choose'\nwhose='meal-planning'\n\
                        title='Choose'\ndetails='Choose for {{family}}.'\n[[job.step]]\n\
                        id='write'\nwhose='cooking'\ntitle='Write'\ndetails='Write.'\n\
                        after=['choose']\n";

    #[test]
    fn what_is_switched_off_for_good_does_not_go_on() {
        let (_dir, house, jobs) = house(DIGEST, "[jobs.digest]\noff=true");
        let jobs = jobs.unwrap();
        let digest = jobs.find("digest").unwrap();
        set_paused(&house, digest, true).unwrap();
        let no = set_paused(&house, digest, false).unwrap_err();
        assert!(no.to_string().contains("[jobs.digest]"), "{no}");
    }

    #[test]
    fn a_job_can_have_steps_that_follow_each_other() {
        let (_d, _h, jobs) = house(PLAN, "");
        let plan = jobs.unwrap().find("plan").unwrap().clone();
        assert_eq!(plan.steps[1].whose, Domain::Cooking);
        assert_eq!(plan.steps[1].after, ["choose"]);
    }

    #[test]
    fn a_household_can_move_a_job_or_switch_it_off() {
        let own = "[household]\nname='X'\n[jobs.digest]\nat='07:15'\ndays=['sat','sun']\noff=true";
        let (_d, _h, jobs) = house(DIGEST, own);
        let digest = jobs.unwrap().find("digest").unwrap().clone();
        assert_eq!(digest.at, NaiveTime::from_hms_opt(7, 15, 0).unwrap());
        assert_eq!(digest.days, [Weekday::Sat, Weekday::Sun]);
        assert!(digest.off);
    }

    #[test]
    fn a_mistake_is_reported_and_never_guessed_at() {
        for (jobs, own) in [
            (DIGEST, "[jobs.digets]\noff=true"),
            (DIGEST, "[jobs.digest]\nat='8am'"),
            (DIGEST, "[jobs.digest]\ntime='08:00'"),
            (DIGEST, "[household.planning]\nday_utc='FRI'"),
            (&DIGEST.replace("run='true'\n", ""), ""),
            (&DIGEST.replace("late_ok_hours=3", ""), ""),
            (&DIGEST.replace("on_answer='Do it.'", ""), ""),
            (&DIGEST.replace("Do it.", "Do {{tihs}}."), ""),
            (&format!("{DIGEST}{STEP}"), ""),
            (&PLAN.replace("'cooking'", "'cookery'"), ""),
            (&PLAN.replace("{{family}}", "{{famly}}"), ""),
            (&PLAN.replace("after=['choose']", "after=['chose']"), ""),
            (&PLAN.replace("id='write'", "id='choose'"), ""),
        ] {
            assert!(house(jobs, own).2.is_err(), "{jobs} / {own}");
        }
    }
}
