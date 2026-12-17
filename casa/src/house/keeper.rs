//! The keeper: one small loop that keeps the house going.
//!
//! It makes sure WG runs, starts the recurring jobs, picks work up again once Claude can be
//! reached, and tells the owner when only they can help. It uses no AI itself, so it keeps working
//! exactly when the helpers cannot.

use std::collections::BTreeMap;
use std::fs::File;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Result, anyhow, bail, ensure};
use chrono::{DateTime, Duration, Local, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use worksgood::disk_sentinel::probe_mount;
use worksgood::graph::Status;

use super::claude::Reach;
use super::jobs::{self, Jobs};
use super::{
    House, again, engine, lock, people, questions, read_state, running, stop_all, tasks,
    update_state,
};

/// Seconds between two rounds when nothing happens.
const EVERY: u32 = 15;

/// What the keeper last saw, for `casa status` and for itself after a restart.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Heartbeat {
    pub at: Option<DateTime<Utc>>,
    pub pid: u32,
    /// What is wrong, by part, since when, and whether the owner knows.
    #[serde(default)]
    pub problems: BTreeMap<String, Problem>,
    /// Messages the owner has not received yet.
    #[serde(default)]
    pub unsent: Vec<String>,
    /// The day on which the task list was last cleared.
    #[serde(default)]
    pub tidied: Option<NaiveDate>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Problem {
    pub what: String,
    pub since: DateTime<Utc>,
    pub told: bool,
}

const FILE: &str = "keeper.json";

/// How long something may be wrong before the owner hears about it. Most of it repairs itself.
fn patience() -> Duration {
    Duration::minutes(30)
}

impl Heartbeat {
    pub fn read(house: &House) -> Result<Self> {
        read_state(&house.state(FILE))
    }

    /// Seen in the last two minutes.
    pub fn alive(&self, now: DateTime<Utc>) -> bool {
        self.at.is_some_and(|t| now - t < Duration::minutes(2))
    }

    fn note(&mut self, part: &str, result: Result<()>, now: DateTime<Utc>) {
        let Err(e) = result else {
            if self.problems.remove(part).is_some_and(|p| p.told) {
                self.unsent.push(format!("Sorted: {part} is fine again."));
            }
            return;
        };
        let p = self.problem(part, &e, now);
        if !p.told && now - p.since >= patience() {
            p.told = true;
            let news = format!(
                "Something in the house needs a look: {part} hasn't worked since {}.\n\nIt says: {}",
                p.since.with_timezone(&Local).format("%H:%M on %A"),
                p.what
            );
            self.unsent.push(news);
        }
    }

    fn problem(&mut self, part: &str, e: &anyhow::Error, now: DateTime<Utc>) -> &mut Problem {
        let what = format!("{e:#}");
        let p = self.problems.entry(part.into()).or_insert_with(|| {
            eprintln!("[casa] {part}: {what}");
            Problem {
                what: String::new(),
                since: now,
                told: false,
            }
        });
        p.what = what;
        p
    }

    /// The owner cannot be reached. A message about that would not arrive either, so only
    /// `casa status` shows it.
    fn note_unheard(&mut self, told: Result<()>, now: DateTime<Utc>) {
        const PART: &str = "telling the owner";
        match told {
            Ok(()) => drop(self.problems.remove(PART)),
            Err(e) => drop(self.problem(PART, &e, now)),
        }
    }
}

/// Run the keeper in the background. `log` gets what it has to say.
pub fn start(house: &House, jobs_file: &Path, log: &Path) -> Result<()> {
    // Better to hear about these here than to find them in a log.
    house.check_moved_in()?;
    Jobs::load(house, jobs_file)?;
    if !running(house, "keeper watch")?.is_empty() {
        println!("The keeper is already running.");
        return Ok(());
    }
    stop(house)?;
    let log_file = File::options().create(true).append(true).open(log)?;
    let mut keeper = itself(house, jobs_file, "watch")?;
    keeper
        .stdin(Stdio::null())
        .stdout(log_file.try_clone()?)
        .stderr(log_file);
    // SAFETY: setsid(2) may be called between fork and exec. It lets the keeper outlive the
    // terminal it was started from.
    unsafe {
        keeper.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let began = Utc::now();
    keeper.spawn()?;
    for _ in 0..120 {
        std::thread::sleep(std::time::Duration::from_millis(250));
        if Heartbeat::read(house)?.at.is_some_and(|at| at > began) {
            return Ok(());
        }
    }
    bail!("the keeper did not start; {} may say why", log.display())
}

pub fn stop(house: &House) -> Result<()> {
    stop_all(house, "keeper watch")?;
    stop_all(house, "keeper run")
}

/// Keep the keeper running, whatever happens to it.
pub fn watch(house: &House, jobs_file: &Path) -> Result<()> {
    while !itself(house, jobs_file, "run")?.status()?.success() {
        eprintln!("[casa] the keeper stopped; it starts again in a moment");
        std::thread::sleep(std::time::Duration::from_secs(5));
    }
    Ok(())
}

fn itself(house: &House, jobs_file: &Path, what: &str) -> Result<Command> {
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg("--dir")
        .arg(&house.wg)
        .args(["keeper", what, "--file"])
        .arg(jobs_file);
    command.current_dir(&house.root);
    Ok(command)
}

/// Run until stopped. Only one keeper runs per house; a second one leaves at once.
pub fn run(house: &House, jobs_file: &Path) -> Result<()> {
    house.check_moved_in()?;
    // Not `keeper.lock`: that one guards the keeper's own notes, and it would wait for itself.
    let Some(_only) = lock(&house.state("only-one-keeper.lock"), false)? else {
        println!("The keeper is already running.");
        return Ok(());
    };
    println!("Keeping {}", house.root.display());
    loop {
        let before = last_change(house);
        if let Err(e) = tick(house, jobs_file, Local::now(), &|text| {
            people::tell_owner(house, text)
        }) {
            eprintln!("[casa] {e:#}");
        }
        // Sooner when the task list changes, so that work flows from one helper to the next.
        for _ in 0..EVERY {
            std::thread::sleep(std::time::Duration::from_secs(1));
            if last_change(house) != before {
                break;
            }
        }
    }
}

fn last_change(house: &House) -> Option<std::time::SystemTime> {
    std::fs::metadata(house.wg.join("graph.jsonl"))
        .and_then(|m| m.modified())
        .ok()
}

/// One round. Each part stands alone: what breaks one must not stop the others.
pub fn tick(
    house: &House,
    jobs_file: &Path,
    local: DateTime<Local>,
    tell: &dyn Fn(&str) -> Result<()>,
) -> Result<()> {
    let now = local.to_utc();
    let mut beat = Heartbeat::read(house)?;
    let engine = keep_engine(house);
    let starts = engine.as_ref().map_or(Ok(()), |e| helpers_start(house, e));
    beat.note("the engine", engine.map(drop), now);
    beat.note("starting helpers", starts, now);
    beat.note("picking work up again", pick_up(house, now), now);
    let jobs = Jobs::load(house, jobs_file);
    let on_answer = jobs.as_ref().map_err(|e| anyhow!("{e:#}"));
    let on_answer = on_answer.and_then(|jobs| jobs.on_answer(house, local.date_naive()));
    beat.note(
        "asking people",
        questions::tick(house, &on_answer, now),
        now,
    );
    beat.note(
        "the task list",
        tasks::adopt(house).and(tasks::carry_on(house)),
        now,
    );
    let tidied = tidy(house, &mut beat, local.date_naive());
    beat.note("clearing the task list", tidied, now);
    let broken = again::tick(house, now).map(|news| beat.unsent.extend(news));
    beat.note("trying again", broken, now);
    let jobs = jobs.and_then(|jobs| jobs::tick(house, &jobs, &local, &mut beat.unsent));
    beat.note("the regular jobs", jobs, now);
    let minute = |t: DateTime<Utc>| t.timestamp() / 60;
    if beat.at.map(minute) != Some(minute(now)) {
        beat.note("sending reminders", remind(house), now);
    }

    let mut told = Ok(());
    let brain = super::brain(&house.wg);
    let usable = brain.as_ref().map(drop).map_err(|e| anyhow!("{e:#}"));
    beat.note("the helpers' model", usable, now);
    if let Ok(brain) = brain
        && let Some(text) = Reach::read(house)?.news(&brain, now)
    {
        told = tell(&text);
        if told.is_ok() {
            Reach::update(house, |r| r.told_owner = r.trouble.map(|_| now))?;
        }
    }
    // Kept until it arrives: what broke may be the very thing that carries the message.
    while told.is_ok()
        && let Some(text) = beat.unsent.first()
    {
        told = tell(text);
        if told.is_ok() {
            beat.unsent.remove(0);
        }
    }
    beat.note_unheard(told, now);
    beat.at = Some(now);
    beat.pid = std::process::id();
    update_state(&house.state(FILE), |b: &mut Heartbeat| *b = beat)
}

/// Send what is due, from the plan and from "remind me ...". A program of its own does it, so that
/// a connection that hangs cannot hold up the house.
fn remind(house: &House) -> Result<()> {
    let mut remind = Command::new(std::env::current_exe()?);
    remind.arg("--dir").arg(&house.wg);
    remind.args(["telegram", "remind"]).current_dir(&house.root);
    let (exit, said, errors) = super::run_within(&mut remind, super::ONE_COMMAND)?;
    ensure!(exit == Some(0), "{}", errors.trim());
    if !said.starts_with("Nothing due") {
        print!("{said}");
    }
    eprint!("{errors}");
    Ok(())
}

/// Once a day, take what ended a week ago off the task list. Not sooner: people still ask about it, and
/// what went wrong may be waiting for its next attempt. WG lets no task do this, so it is no regular job.
fn tidy(house: &House, beat: &mut Heartbeat, today: NaiveDate) -> Result<()> {
    if beat.tidied != Some(today) {
        house.wg(&["gc", "--include-done", "--older", "7d"])?;
        beat.tidied = Some(today);
    }
    Ok(())
}

/// What WG says about itself, after it was started if need be.
fn keep_engine(house: &House) -> Result<Value> {
    if let Some(status) = engine::status(house)? {
        return Ok(status);
    }
    eprintln!("[casa] WG was not running; starting it");
    engine::start(house)?;
    Ok(Value::Null)
}

/// Whether the work there is gets started. WG may have a reason not to, and says so only here.
fn helpers_start(house: &House, engine: &Value) -> Result<()> {
    let [free, needed] = [probe_mount(&house.root)?.free_bytes, engine::ROOM].map(|b| b >> 20);
    ensure!(
        free > needed,
        "the disk of this computer is full. {free} MB are left, and the helpers need {needed}."
    );
    let wg = &engine["coordinator"];
    let reason = wg["admission_deferred_reason"]
        .as_str()
        .unwrap_or("it gives no reason");
    // With somebody at work, the next one may just have to wait.
    let stuck = wg["dispatch_state"] == "admission-deferred" && wg["agents_alive"] == 0;
    ensure!(!stuck, "{reason}");
    Ok(())
}

/// Start the tasks that only stopped because Claude could not be reached.
fn pick_up(house: &House, now: DateTime<Utc>) -> Result<()> {
    if Reach::read(house)?.waiting.is_empty() {
        return Ok(());
    }
    let due = Reach::update(house, |r| r.due(now))?;
    let graph = house.graph()?;
    for id in due {
        let task = graph.get_task(&id);
        let stopped = task.filter(|t| matches!(t.status, Status::Failed | Status::Incomplete));
        if stopped.is_some_and(|t| !tasks::too_late(t, now)) {
            eprintln!("[casa] picking up {id}");
            house.wg(&["retry", &id])?;
        } else {
            // It no longer makes sense, or it has gone on without us.
            Reach::update(house, |r| r.waiting.remove(&id))?;
        }
    }
    Ok(())
}

/// How the house is doing, in words.
pub fn report(house: &House, now: DateTime<Utc>) -> Result<(bool, String)> {
    let beat = Heartbeat::read(house)?;
    let reach = Reach::read(house)?;
    let mut lines = vec![];
    if !beat.alive(now) {
        lines.push("The keeper is not running, so regular jobs will not start.".to_string());
    }
    for (part, p) in &beat.problems {
        lines.push(format!("Problem with {part}: {}", p.what));
    }
    if let (Some(trouble), Ok(brain)) = (reach.trouble, super::brain(&house.wg)) {
        let what = trouble.in_short(&brain);
        lines.push(match reach.waiting.len() {
            0 => format!("{what}."),
            waiting => format!("{what}; {waiting} waiting."),
        });
    }
    let fine = lines.is_empty();
    if fine {
        lines.push("All is well.".into());
    }
    Ok((fine, lines.join("\n")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn work_that_nobody_starts_is_a_problem() {
        let dir = tempfile::tempdir().unwrap();
        let house = House::new(dir.path()).unwrap();
        let problem = |alive| {
            let wg = json!({
                "dispatch_state": "admission-deferred",
                "admission_deferred_reason": "no room",
                "agents_alive": alive,
            });
            let found = helpers_start(&house, &json!({ "coordinator": wg }));
            found.err().map(|e| e.to_string())
        };
        assert_eq!(problem(0).as_deref(), Some("no room"));
        assert_eq!(problem(1), None);
        helpers_start(&house, &Value::Null).unwrap();
    }

    #[test]
    fn a_problem_reaches_the_owner_once_if_it_lasts_and_again_when_it_is_over() {
        let mut beat = Heartbeat::default();
        let at = |min| DateTime::from_timestamp(1_797_000_000, 0).unwrap() + Duration::minutes(min);
        beat.note("the engine", Err(anyhow!("down")), at(0));
        beat.note("the engine", Err(anyhow!("down")), at(29));
        assert!(beat.unsent.is_empty());
        beat.note("the engine", Err(anyhow!("down")), at(30));
        beat.note("the engine", Err(anyhow!("down")), at(90));
        assert_eq!(beat.unsent.len(), 1, "{:?}", beat.unsent);
        beat.note("the engine", Ok(()), at(91));
        assert_eq!(beat.unsent.len(), 2);
        assert!(beat.problems.is_empty());
    }

    #[test]
    fn an_owner_who_cannot_be_reached_is_a_problem_but_no_message() {
        let mut beat = Heartbeat::default();
        let now = Utc::now();
        for minutes in [0, 60] {
            let at = now + Duration::minutes(minutes);
            beat.note_unheard(Err(anyhow!("no bot")), at);
        }
        assert_eq!(beat.problems["telling the owner"].what, "no bot");
        assert_eq!(beat.problems["telling the owner"].since, now);
        beat.note_unheard(Ok(()), now);
        assert!(beat.problems.is_empty() && beat.unsent.is_empty());
    }

    #[test]
    fn a_problem_that_passes_is_never_mentioned() {
        let mut beat = Heartbeat::default();
        let now = Utc::now();
        beat.note("the engine", Err(anyhow!("down")), now);
        beat.note("the engine", Ok(()), now + Duration::minutes(5));
        assert!(beat.unsent.is_empty());
    }
}
