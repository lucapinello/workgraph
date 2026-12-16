//! Work that broke off.
//!
//! WG notes that a task failed and leaves it at that. Mostly nothing was wrong with the work: the
//! computer was switched off, or the helper's program crashed. So it gets a few more chances. When
//! they do not help, or the helper says that the work cannot be done, the owner hears it, once.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, ensure};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use worksgood::graph::{Status, Task, WorkGraph};

use super::claude::Reach;
use super::{House, read_state, tasks, update_state};

/// Minutes to wait before each new attempt.
const AGAIN: [i64; 3] = [2, 10, 30];

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Chances {
    used: usize,
    next: Option<DateTime<Utc>>,
    /// There will be no other attempt, and whoever had to hear about it has heard.
    over: bool,
}

type Book = BTreeMap<String, Chances>;

const FILE: &str = "broke-off.json";

#[derive(Debug, PartialEq, Eq)]
enum Step {
    Wait,
    Plan(DateTime<Utc>),
    Retry,
    GiveUp(&'static str),
}

impl Chances {
    fn step(&self, task: &Task, now: DateTime<Utc>) -> Step {
        if self.over {
            Step::Wait
        } else if cannot_be_done(task) {
            Step::GiveUp("This couldn't be done")
        } else if tasks::too_late(task, now) {
            Step::GiveUp("This broke off, and now it is too late to try again")
        } else if let Some(next) = self.next {
            if now >= next { Step::Retry } else { Step::Wait }
        } else if let Some(wait) = AGAIN.get(self.used) {
            Step::Plan(now + Duration::minutes(*wait))
        } else {
            Step::GiveUp("I tried this a few times and it didn't work")
        }
    }
}

/// The helper's own verdict (`wg fail`), and not the end of a run that crashed or was cut off.
fn cannot_be_done(task: &Task) -> bool {
    let last = task.lifecycle.audit.last();
    task.failure_class.is_none() && last.is_some_and(|e| e.event_kind == "attempt-failed")
}

fn stopped(task: &Task) -> bool {
    let stopped = matches!(task.status, Status::Failed | Status::Incomplete);
    stopped && !task.paused && !task.id.starts_with('.')
}

/// One pass over the task list. Returns what the owner should be told.
pub fn tick(house: &House, now: DateTime<Utc>) -> Result<Vec<String>> {
    let graph = house.graph()?;
    // These start again as soon as what stopped them has passed.
    let mut others: BTreeSet<String> = tasks::turned_away_before(house)?;
    others.extend(Reach::read(house)?.waiting.into_keys());

    let mut news = vec![];
    let mut trouble = vec![];
    let book: Book = read_state(&house.state(FILE))?;
    let mut next = still_matters(book.clone(), &graph);
    for task in graph
        .tasks()
        .filter(|t| stopped(t) && !others.contains(&t.id))
    {
        let chances = next.entry(task.id.clone()).or_default();
        match chances.step(task, now) {
            Step::Wait => {}
            Step::Plan(at) => chances.next = Some(at),
            Step::Retry => match house.wg(&["retry", &task.id]) {
                Ok(_) => (chances.used, chances.next) = (chances.used + 1, None),
                Err(e) => trouble.push(format!("{}: {e:#}", task.id)),
            },
            Step::GiveUp(why) => {
                chances.over = true;
                let said = last_words(house, task);
                news.push(format!("{why}: {}.\n\nIt said: {said}", task.title));
            }
        }
    }
    if next != book {
        update_state(&house.state(FILE), |b: &mut Book| *b = next)?;
    }
    ensure!(trouble.is_empty(), "{}", trouble.join("; "));
    Ok(news)
}

/// Without what is finished, and what somebody started again after it was given up.
fn still_matters(mut book: Book, graph: &WorkGraph) -> Book {
    book.retain(|id, chances| match graph.get_task(id) {
        None => false,
        Some(t) if stopped(t) => true,
        Some(t) => !chances.over && !matches!(t.status, Status::Done | Status::Abandoned),
    });
    book
}

/// No more attempts for this one, and nothing to tell: something newer has taken its place.
pub fn let_go(house: &House, task: &str) -> Result<()> {
    Reach::update(house, |r| r.waiting.remove(task))?;
    update_state(&house.state(FILE), |b: &mut Book| {
        b.entry(task.into()).or_default().over = true
    })
}

/// The work that stopped for good.
pub fn given_up(house: &House) -> Result<BTreeSet<String>> {
    let book: Book = read_state(&house.state(FILE))?;
    let over = book.into_iter().filter(|(_, chances)| chances.over);
    Ok(over.map(|(id, _)| id).collect())
}

pub fn is_over(house: &House, task: &str) -> Result<bool> {
    Ok(given_up(house)?.contains(task))
}

/// Whether nothing more will come of this task: it is done, or given up.
pub fn has_ended(house: &House, task: &Task) -> Result<bool> {
    Ok(match task.status {
        Status::Done | Status::Abandoned => true,
        Status::Failed | Status::Incomplete => is_over(house, &task.id)?,
        _ => false,
    })
}

/// What the run last said: its report, or else the reason WG has.
pub fn last_words(house: &House, task: &Task) -> String {
    let said = std::fs::read_to_string(tasks::report(house, &task.id)).unwrap_or_default();
    let last = said.lines().rev().map(str::trim).find(|l| !l.is_empty());
    let words = last.or(task.failure_reason.as_deref()).unwrap_or("nothing");
    words.chars().take(300).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use worksgood::graph::FailureClass;

    fn at(min: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_797_000_000, 0).unwrap() + Duration::minutes(min)
    }

    fn crashed() -> Task {
        Task {
            status: Status::Failed,
            failure_class: Some(FailureClass::AgentExitNonzero),
            started_at: Some(at(-5).to_rfc3339()),
            ..Task::default()
        }
    }

    #[test]
    fn work_that_broke_off_gets_three_more_chances_and_then_the_owner_hears_it_once() {
        let task = crashed();
        let mut c = Chances::default();
        let mut now = 0;
        for wait in AGAIN {
            assert_eq!(c.step(&task, at(now)), Step::Plan(at(now + wait)));
            c.next = Some(at(now + wait));
            assert_eq!(c.step(&task, at(now + wait - 1)), Step::Wait);
            now += wait;
            assert_eq!(c.step(&task, at(now)), Step::Retry);
            (c.used, c.next) = (c.used + 1, None);
        }
        assert!(matches!(c.step(&task, at(now)), Step::GiveUp(_)));
        c.over = true;
        assert_eq!(c.step(&task, at(now)), Step::Wait);
    }

    #[test]
    fn what_is_long_past_is_not_started_again() {
        let chances = Chances {
            next: Some(at(2)),
            ..Chances::default()
        };
        assert_eq!(chances.step(&crashed(), at(47 * 60)), Step::Retry);
        assert!(matches!(
            chances.step(&crashed(), at(49 * 60)),
            Step::GiveUp(_)
        ));
        let until = format!("{}{}", tasks::UNTIL, at(60).to_rfc3339());
        let dinner = Task {
            tags: vec![until],
            ..crashed()
        };
        assert_eq!(chances.step(&dinner, at(59)), Step::Retry);
        assert!(matches!(chances.step(&dinner, at(61)), Step::GiveUp(_)));
    }

    #[test]
    fn starting_it_by_hand_after_it_was_given_up_gives_it_all_its_chances_back() {
        let book = |over| {
            Book::from([(
                "t".into(),
                Chances {
                    used: 3,
                    next: None,
                    over,
                },
            )])
        };
        let graph = |status| {
            let mut g = WorkGraph::new();
            let task = Task {
                id: "t".into(),
                status,
                ..Task::default()
            };
            g.add_node(worksgood::graph::Node::Task(task));
            g
        };
        assert!(still_matters(book(true), &graph(Status::Open)).is_empty());
        assert!(still_matters(book(false), &graph(Status::Done)).is_empty());
        assert_eq!(
            still_matters(book(false), &graph(Status::InProgress)).len(),
            1,
            "its own try"
        );
        assert_eq!(still_matters(book(true), &graph(Status::Failed)).len(), 1);
    }
}
