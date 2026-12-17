//! Household tasks on stock WG.
//!
//! WG's default task is a code change: it is done once a commit has landed, and it cannot finish
//! while the folder has uncommitted work. Nothing the house does is like that. Its tasks are WG's
//! "report" kind instead, which end with a file or a message and leave git alone.

use std::collections::BTreeSet;
use std::path::PathBuf;

use anyhow::{Context, Result};
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use worksgood::graph::{CompletionContract, CompletionDisposition, Status, Task};

use super::{House, lock, people, questions, read_state, update_state};

#[derive(Debug, Default, Clone)]
pub struct NewTask {
    pub title: String,
    pub id: Option<String>,
    pub details: String,
    /// A fixed command instead of an AI helper.
    pub run: Option<String>,
    pub after: Vec<String>,
    pub tags: Vec<String>,
    /// Whose it is: a helper or a person, by name or by agent id.
    pub whose: Option<String>,
    pub model: Option<String>,
    pub timeout: Option<String>,
    /// When it stops making sense to start it again.
    pub until: Option<DateTime<Utc>>,
}

/// The tag that keeps [`NewTask::until`] on the task.
pub const UNTIL: &str = "casa:until=";

/// The tag that names the task whose helper created this one.
pub const FROM: &str = "casa:from=";

/// Whether it is too late to start this again. Without a time of its own, work gets two days.
pub fn too_late(task: &Task, now: DateTime<Utc>) -> bool {
    let time = |text: &str| DateTime::parse_from_rfc3339(text).ok().map(|t| t.to_utc());
    let until = task
        .tags
        .iter()
        .find_map(|t| t.strip_prefix(UNTIL))
        .and_then(time);
    let started = task.started_at.as_deref().and_then(time);
    until
        .or(started.map(|t| t + Duration::days(2)))
        .is_some_and(|until| now > until)
}

/// Create a household task. It stays a draft, which WG does not start, until [`release`].
pub fn draft(house: &House, task: &NewTask) -> Result<String> {
    let mut args = vec!["add", "-d", &task.details];
    let options = [
        ("--id", &task.id),
        ("--exec", &task.run),
        ("--model", &task.model),
        ("--timeout", &task.timeout),
    ];
    for (flag, value) in options {
        if let Some(value) = value {
            args.extend([flag, value]);
        }
    }
    if task.run.is_some() {
        args.extend(["--exec-mode", "shell"]);
    }
    let until = task
        .until
        .map(|t| format!("{UNTIL}{}", t.to_rfc3339_opts(SecondsFormat::Secs, true)));
    for tag in task.tags.iter().chain(&until) {
        args.extend(["--tag", tag]);
    }
    for id in &task.after {
        args.extend(["--after", id]);
    }
    if task.after.is_empty() {
        // Otherwise a helper's task would quietly wait for the task it is working on.
        args.push("--independent");
    }
    args.extend(["--", &task.title]);
    let said = house.wg(&args)?;
    let id = match &task.id {
        Some(id) => id.clone(),
        None => id_in(&said).with_context(|| format!("`wg add` named no task: {said}"))?,
    };
    finish_draft(house, &id, task)?;
    Ok(id)
}

fn finish_draft(house: &House, id: &str, task: &NewTask) -> Result<()> {
    house.wg(&["contract", id, "report"])?;
    match &task.whose {
        Some(who) => give(house, id, who),
        None => Ok(()),
    }
}

/// Create tasks that belong together, each with an id of its own, and start them. If that was
/// interrupted, this carries on from there.
pub fn create(house: &House, tasks: &[NewTask]) -> Result<Vec<String>> {
    let graph = house.graph()?;
    let mut ids = vec![];
    let mut drafts = vec![];
    for task in tasks {
        let id = task.id.clone().context("the task has no id")?;
        match graph.get_task(&id).map(|t| t.paused) {
            None => drop(draft(house, task)?),
            Some(true) => finish_draft(house, &id, task)?,
            Some(false) => {
                ids.push(id);
                continue;
            }
        }
        drafts.push(id.clone());
        ids.push(id);
    }
    // Not before all of them are there: the first could be done before the last one exists.
    for id in drafts {
        release(house, &id)?;
    }
    Ok(ids)
}

/// Who does it when nobody was named: the helper who left it there while at work on `from`, or else
/// the one who speaks for the house. A helper without a name knows nothing of what the family told them.
pub fn helper_for(house: &House, from: Option<&str>) -> Option<String> {
    let graph = house.graph().ok()?;
    let at_work = from.and_then(|task| graph.get_task(task)?.agent.clone());
    let who = at_work.or_else(|| people::point_of_contact(house))?;
    people::somebody(house, &who).ok().map(|who| who.id)
}

/// Put a task in somebody's name.
fn give(house: &House, id: &str, who: &str) -> Result<()> {
    let who = people::somebody(house, who)?;
    if !who.is_human() {
        return house.wg(&["assign", id, &who.id]).map(drop);
    }
    // `wg assign` also looks up the role, and a person has none.
    crate::graph::edit(&house.wg, |graph| {
        let task = graph.get_task_mut(id).context("the task is gone")?;
        task.agent = Some(who.id);
        Ok(())
    })
}

/// Let WG start the task.
pub fn release(house: &House, id: &str) -> Result<()> {
    house.wg(&["publish", id, "--only"]).map(drop)
}

/// The tasks that [`turned_away`] stopped, until [`adopt`] has put them right.
const TURNED_AWAY: &str = "turned-away.json";

/// Whether WG started this task as a code change. Then the work must not begin: it could never be
/// finished, and the next attempt would do all of it twice.
pub fn turned_away(house: &House, id: &str) -> Result<bool> {
    let graph = house.graph()?;
    let wrong = graph.get_task(id).is_some_and(is_code_change);
    if wrong {
        update_state(&house.state(TURNED_AWAY), |ids: &mut BTreeSet<String>| {
            ids.insert(id.into());
        })?;
    }
    Ok(wrong)
}

pub fn turned_away_before(house: &House) -> Result<BTreeSet<String>> {
    read_state(&house.state(TURNED_AWAY))
}

fn is_code_change(task: &Task) -> bool {
    task.completion_contract == CompletionContract::Land && !task.id.starts_with('.')
}

/// Turn the tasks somebody added with plain `wg add` into household tasks. WG allows that only
/// before a task starts, so one that was quicker has been turned away and starts over.
pub fn adopt(house: &House) -> Result<()> {
    let turned_away = turned_away_before(house)?;
    let graph = house.graph()?;
    let mut result = Ok(());
    for task in graph.tasks().filter(|t| is_code_change(t)) {
        let again = turned_away.contains(&task.id);
        let adopted = match task.status {
            Status::Open if task.assigned.is_none() => make_ours(house, task),
            Status::Failed | Status::Incomplete if again => house
                .wg(&["retry", &task.id])
                .and_then(|_| make_ours(house, task)),
            _ => continue,
        };
        if adopted.is_ok() && again {
            update_state(&house.state(TURNED_AWAY), |ids: &mut BTreeSet<String>| {
                ids.remove(&task.id);
            })?;
        }
        result = result.and(adopted);
    }
    result
}

fn make_ours(house: &House, task: &Task) -> Result<()> {
    let nobodys = task.agent.is_none() && task.exec.is_none();
    if let Some(who) = nobodys.then(|| helper_for(house, None)).flatten() {
        give(house, &task.id, &who)?;
    }
    // Now WG can start it.
    house.wg(&["contract", &task.id, "report"]).map(drop)
}

/// Let the tasks go on that waited for a household task which is now done.
///
/// WG lets a task follow another one only if that one landed a commit, which nothing in a household
/// does. It names the way out itself: remove the link. But the link is also how the next task
/// learns what came before, so it is told that first.
pub fn carry_on(house: &House) -> Result<()> {
    // The keeper and the helper that has just finished may both be at this.
    let _one_at_a_time = lock(&house.state("carry-on.lock"), true)?;
    let graph = house.graph()?;
    let mut result = Ok(());
    for task in graph.tasks().filter(|t| t.status == Status::Open) {
        let before = task.after.iter().filter_map(|id| graph.get_task(id));
        let before: Vec<_> = before.filter(|t| is_done_here(t)).collect();
        if !before.is_empty() {
            result = result.and(go_on(house, task, &before));
        }
    }
    result
}

/// Done, but not in the way WG waits for.
fn is_done_here(task: &Task) -> bool {
    let landed = task.effective_completion_disposition() == Some(CompletionDisposition::Landed);
    task.status == Status::Done && !landed
}

fn go_on(house: &House, task: &Task, before: &[&Task]) -> Result<()> {
    let mut details = task.description.clone().unwrap_or_default();
    for done in before {
        let told = what_came_before(house, done)?;
        if !details.contains(&told) {
            details = format!("{details}\n\n{told}").trim_start().into();
        }
    }
    house.wg(&["edit", &task.id, "-d", &details])?;
    for done in before {
        house.wg(&["rm-dep", &task.id, &done.id])?;
    }
    Ok(())
}

/// What the next task should know about this one.
fn what_came_before(house: &House, task: &Task) -> Result<String> {
    if let Some(answer) = questions::answer(house, task)? {
        return Ok(format!(
            "The house asked: {}\nThe answer: {answer}",
            task.title
        ));
    }
    let mut told = format!("Done before this: {} (`{}`)", task.title, task.id);
    if !task.artifacts.is_empty() {
        told += &format!("\nFiles: {}", task.artifacts.join(", "));
    }
    for note in notes(task) {
        told += &format!("\n- {note}");
    }
    Ok(told)
}

/// The last things its helper noted. WG signs its own notes, all but the ones about the task's
/// state.
fn notes(task: &Task) -> Vec<&str> {
    let own = task
        .log
        .iter()
        .filter(|l| l.actor.is_none() && !l.message.starts_with("Task "));
    let mut last: Vec<_> = own.rev().take(5).map(|l| l.message.trim()).collect();
    last.reverse();
    last
}

/// Where a task leaves a few words about how it went when it made no file of its own.
pub fn report(house: &House, task: &str) -> PathBuf {
    house.state("reports").join(format!("{task}.md"))
}

/// The id in "Added task: Some title (some-id)".
fn id_in(said: &str) -> Option<String> {
    let line = said.lines().find(|l| l.starts_with("Added task"))?;
    let id = line.rsplit_once('(')?.1.strip_suffix(')')?;
    Some(id.to_string()).filter(|id| !id.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passes_on_what_the_helper_noted_and_not_what_wg_did() {
        let note = |actor: Option<&str>, message: &str| worksgood::graph::LogEntry {
            timestamp: "2026-12-15T10:00:00Z".into(),
            actor: actor.map(Into::into),
            user: None,
            message: message.into(),
        };
        let task = Task {
            log: vec![
                note(None, "Task published"),
                note(Some("agent-1"), "Spawned by coordinator"),
                note(None, "Thursday is the long day, so soup"),
                note(Some("completion-done"), "Done derived from manifest"),
            ],
            ..Task::default()
        };
        assert_eq!(notes(&task), ["Thursday is the long day, so soup"]);
    }

    #[test]
    fn reads_the_new_id_even_when_the_title_has_brackets() {
        let said = "Added task: Dinner (the good one) (dinner-the-good)\n  Task is paused";
        assert_eq!(id_in(said).as_deref(), Some("dinner-the-good"));
        assert_eq!(id_in("Error: something else"), None);
    }
}
