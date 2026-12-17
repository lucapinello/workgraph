//! Questions the house has for one person.
//!
//! WG parks a task that is assigned to a person until they answer. It would also ask them, but only
//! through a bot of their own, and in a Casa house every bot is a helper's. So nobody was asked:
//! one house collected 32 questions in four months and sent none of them. And when an answer does
//! arrive, WG takes it as evidence, not as permission to finish, and waits on. So the house asks,
//! and the house closes the question.
//!
//! The title of such a task is the question itself, word for word. Its details are for the helpers.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result, anyhow};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use worksgood::graph::{Status, Task, WaitCondition, WaitSpec, WorkGraph};

use super::people::{self, Answer, Sent};
use super::tasks::{self, NewTask};
use super::{House, again, read_state, update_state};
use crate::commands::service::human_dispatch::{PARK_LOG_MARKER, button_token};
use crate::graph::HouseholdTask;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Asked {
    at: DateTime<Utc>,
    /// The message we sent. Nothing if they answered before we could, at the kitchen screen.
    sent: Option<Sent>,
}

/// The questions that are out, or answered a moment ago, by task.
type Book = BTreeMap<String, Asked>;

const FILE: &str = "questions.json";

/// Whether the task waits for a person to say something.
pub fn waits_for_person(task: &Task) -> bool {
    let (WaitSpec::All(on) | WaitSpec::Any(on)) = match &task.wait_condition {
        Some(spec) if task.status == Status::Waiting => spec,
        _ => return false,
    };
    on.iter().any(|c| matches!(c, WaitCondition::HumanInput))
}

/// Whether the task is a question to a person, answered or not.
pub fn is_one(task: &Task) -> bool {
    since(task).is_some()
}

/// When WG started to wait for the person. `None` if this was never a question.
fn since(task: &Task) -> Option<&str> {
    let parked = task
        .log
        .iter()
        .find(|l| l.message.contains(PARK_LOG_MARKER));
    parked.map(|l| l.timestamp.as_str())
}

/// What the person has answered, if this is a question and they have.
pub fn answer(house: &House, task: &Task) -> Result<Option<String>> {
    let Some(since) = since(task) else {
        return Ok(None);
    };
    let said = worksgood::messages::list_messages(&house.wg, &task.id)?;
    let said = said.into_iter().filter(|m| !m.sender.starts_with("agent-"));
    let said: Vec<_> = said
        .filter(|m| m.timestamp.as_str() > since)
        .map(|m| m.body)
        .collect();
    Ok(Some(said.join("\n")).filter(|s| !s.trim().is_empty()))
}

/// Close a question that has been answered.
pub fn settle(house: &House, id: &str) -> Result<()> {
    let graph = house.graph()?;
    let Some(task) = graph.get_task(id).filter(|t| !t.status.is_terminal()) else {
        return Ok(());
    };
    let Some(answer) = answer(house, task)? else {
        return Ok(());
    };
    let who = people::assigned(house, task.agent.as_deref().unwrap_or_default())?;
    let who = who.map_or_else(|| "They".into(), |w| w.name);
    let reason = format!("{who} answered: {answer}");
    // Somebody still has to do something with the answer.
    update_state(&house.state(FILE), |b: &mut Book| {
        let unasked = || Asked {
            at: Utc::now(),
            sent: None,
        };
        b.entry(id.into()).or_insert_with(unasked);
    })?;
    house
        .wg(&["done", id, "--operator-accept", "--reason", &reason])
        .map(drop)
}

/// Ask what has not been asked yet, close what has been answered, and pass the answers on.
/// `on_answer` says what to do with one that no task is waiting for.
pub fn tick(house: &House, on_answer: &Result<String>, now: DateTime<Utc>) -> Result<()> {
    let graph = house.graph()?;
    let book: Book = read_state(&house.state(FILE))?;
    let mut result = Ok(());
    // One person who cannot be reached must not keep the others from being asked.
    for task in graph
        .tasks()
        .filter(|t| !t.status.is_terminal() && since(t).is_some())
    {
        result = result.and(if answer(house, task)?.is_some() {
            settle(house, &task.id)
        } else if waits_for_person(task) && !book.contains_key(&task.id) {
            ask(house, task, now)
        } else {
            Ok(())
        });
    }
    for id in read_state::<Book>(&house.state(FILE))?.keys() {
        result = result.and(pass_on(house, id, on_answer));
    }
    result
}

fn ask(house: &House, task: &Task, now: DateTime<Utc>) -> Result<()> {
    let who = people::assigned(house, task.agent.as_deref().unwrap_or_default())?;
    let who = who.with_context(|| {
        format!(
            "{:?} is for someone who has not joined the house on Telegram",
            task.title
        )
    })?;
    let buttons = task.choices();
    let answer = if buttons.is_empty() {
        Answer::Words
    } else {
        let token = |c: crate::graph::TaskChoice| (button_token(&task.id, &c.key), c.label);
        Answer::Buttons(buttons.into_iter().map(token).collect())
    };
    // Whoever asks is also the one who writes.
    let asks = tasks::left_by(task).and_then(|from| tasks::helper_for(house, Some(from)));
    let sent = people::write_to(house, &who, asks.as_deref(), &task.title, &answer)?;
    update_state(&house.state(FILE), |b: &mut Book| {
        let sent = Some(sent);
        b.insert(task.id.clone(), Asked { at: now, sent });
    })
}

/// On the tasks that apply an answer.
const APPLIES: &str = "casa:answer";

/// Forget a question that is over, once its answer is in good hands. An answer that no task was
/// waiting for would have no effect, so somebody gets to apply it.
fn pass_on(house: &House, id: &str, how: &Result<String>) -> Result<()> {
    let graph = house.graph()?;
    let question = graph.get_task(id);
    if question.is_some_and(|t| !t.status.is_terminal()) {
        return Ok(());
    }
    let question = question.filter(|t| t.status == Status::Done);
    if let Some(question) = question
        && !graph.tasks().any(|t| t.after.contains(&question.id))
        && let Some(answer) = answer(house, question)?
    {
        if !their_turn(house, &graph, question)? {
            return Ok(());
        }
        let how = how.as_ref().map_err(|e| anyhow!("{e:#}"))?;
        tasks::create(house, &[apply(house, question, &answer, how)])?;
    }
    update_state(&house.state(FILE), |b: &mut Book| drop(b.remove(id)))
}

/// Answers change the same plan that the helper who asked may still be writing, so it is one after
/// the other.
fn their_turn(house: &House, graph: &WorkGraph, question: &Task) -> Result<bool> {
    let asked_by = tasks::left_by(question);
    let next_one = format!("{}-answered", question.id);
    for task in graph.tasks().filter(|t| t.id != next_one) {
        let writes = asked_by == Some(task.id.as_str()) || task.tags.iter().any(|t| t == APPLIES);
        if writes && !again::has_ended(house, task)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn apply(house: &House, question: &Task, answer: &str, how: &str) -> NewTask {
    let purpose = question.description.as_deref().unwrap_or("(no notes)");
    NewTask {
        title: format!("Apply the answer to: {}", question.title),
        id: Some(format!("{}-answered", question.id)),
        details: format!(
            "The house asked: {}\nThe answer: {answer}\n\nWhat the question was for: {purpose}\n\n\
             {how}",
            question.title
        ),
        tags: vec![APPLIES.into(), format!("{}{}", tasks::FROM, question.id)],
        whose: tasks::helper_for(house, tasks::left_by(question)),
        ..NewTask::default()
    }
}

/// Record a reply that was made to one of our questions. `None` if it was not.
///
/// The message it replies to is in a private chat, so only the person who was asked can do this.
pub fn reply(house: &House, sent: &Sent, from: &str, text: &str) -> Result<Option<String>> {
    let book: Book = read_state(&house.state(FILE))?;
    let Some((id, _)) = book
        .into_iter()
        .find(|(_, a)| a.sent.as_ref() == Some(sent))
    else {
        return Ok(None);
    };
    record(house, &id, from, text)?;
    Ok(Some(id))
}

fn record(house: &House, id: &str, from: &str, text: &str) -> Result<()> {
    worksgood::messages::send_message(&house.wg, id, text, from, "normal")?;
    settle_now(&house.wg, id);
    Ok(())
}

/// Close a question whose answer has just been recorded. Trouble with it is no news for the person
/// who answered; the keeper tries again.
pub fn settle_now(wg: &Path, id: &str) {
    if let Err(e) = House::new(wg).and_then(|house| settle(&house, id)) {
        eprintln!("[casa] {id} is answered but still open: {e:#}");
    }
}

/// A question that is still open: its task, and what it says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Open {
    pub id: String,
    pub text: String,
}

/// The latest open questions to `person`, for the helper who is talking with them. Nobody else hears
/// of them: they were asked in that person's own chat.
pub fn open(house: &House, person: &str) -> Vec<Open> {
    let Ok(graph) = house.graph() else {
        return vec![];
    };
    let mut open: Vec<_> = graph.tasks().filter(|t| waits_for_person(t)).collect();
    open.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    let theirs = open.into_iter().filter_map(|t| {
        let who = people::assigned(house, t.agent.as_deref()?).ok()??;
        who.name.eq_ignore_ascii_case(person).then(|| Open {
            id: t.id.clone(),
            text: t.title.clone(),
        })
    });
    theirs.take(8).collect()
}

/// What that helper writes on a line of its own when the person has answered one of them.
pub const MARKER: &str = "ANSWER";

/// The part of the helper's instructions about the open questions.
pub fn instructions(open: &[Open]) -> String {
    if open.is_empty() {
        return String::new();
    }
    let list: Vec<_> = open
        .iter()
        .map(|q| format!("- [{}] {}", q.id, q.text))
        .collect();
    format!(
        "The house has asked them this and is still waiting for an answer:\n{}\nIf the message below \
         answers one of them, tell them you got it, and on a separate line at the end write \
         `{MARKER} [<the part in square brackets>]: <their answer, complete enough to understand \
         on its own>`. That line is removed before they see your reply, and the house takes it \
         from there, so do not add a `TASK_CREATE` line for the same thing. Leave it out when they \
         are only asking something back, and do not bring up questions they did not mention.\n\n",
        list.join("\n")
    )
}

/// One `ANSWER [id]: text` line.
pub fn read_marker(line: &str) -> Option<(String, String)> {
    let rest = line
        .trim()
        .strip_prefix(MARKER)?
        .trim_start()
        .strip_prefix('[')?;
    let (id, text) = rest.split_once("]:")?;
    Some((id.trim().to_string(), text.trim().to_string()))
}

/// Record what the helper understood, if that question is still open.
pub fn answered_in_chat(house: &House, from: &str, id: &str, text: &str) -> Result<bool> {
    if text.is_empty() || !open(house, from).iter().any(|q| q.id == id) {
        return Ok(false);
    }
    record(house, id, from, text)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_an_answer_line_and_nothing_else() {
        let (id, text) = read_marker("  ANSWER [theo-nov26]: eating out: at the Rossis' ").unwrap();
        assert_eq!(
            (id.as_str(), text.as_str()),
            ("theo-nov26", "eating out: at the Rossis'")
        );
        for other in [
            "The ANSWER [x]: y",
            "ANSWER: yes",
            "ANSWER [x] yes",
            "answer me",
            "",
        ] {
            assert_eq!(read_marker(other), None, "{other:?}");
        }
    }

    #[test]
    fn says_nothing_about_questions_when_there_are_none() {
        assert_eq!(instructions(&[]), "");
        let q = Open {
            id: "t1".into(),
            text: "Are you home on Friday?".into(),
        };
        assert!(instructions(&[q]).contains("- [t1] Are you home on Friday?"));
    }
}
