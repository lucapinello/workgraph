//! WG's graph types, plus the household facts Casa keeps on a task.
//!
//! Stock WG drops task fields it does not know, and it has an `origin` field of its own
//! that means something else. So Casa never adds fields: who asked, where, and which
//! answer buttons a task offers travel as `casa:` tags. Tags are the one free-form field
//! stock WG preserves, they are written in the same atomic save as the task, and they stay
//! readable in `wg show`.

pub use worksgood::graph::*;

use serde::{Deserialize, Serialize};

const CHANNEL: &str = "casa:channel=";
const CHAT: &str = "casa:chat=";
const REQUESTER: &str = "casa:requester=";
const PERSONA: &str = "casa:persona=";
const BOT: &str = "casa:bot=";
const CHOICE: &str = "casa:choice=";

/// The tag of a task that is a chat itself: somebody wrote to one of the helpers on the website, and the
/// answer is all the work there is.
const CHAT_TURN: &str = "casa-chat";

/// Change the task list while nobody else can.
///
/// Loading, changing and saving as three steps would undo whatever WG's own service did in
/// between. If `change` fails, nothing is saved.
pub fn edit<R>(
    wg: &std::path::Path,
    change: impl FnOnce(&mut WorkGraph) -> anyhow::Result<R>,
) -> anyhow::Result<R> {
    let path = wg.join("graph.jsonl");
    if !path.exists() {
        worksgood::parser::save_graph(&WorkGraph::new(), &path)?;
    }
    let mut result = None;
    worksgood::parser::modify_graph(&path, |graph| {
        let done = change(graph);
        let save = done.is_ok();
        result = Some(done);
        save
    })?;
    result.ok_or_else(|| anyhow::anyhow!("the task list was not changed"))?
}

/// The surface a family ask arrived on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OriginChannel {
    /// A 1:1 Telegram DM the human sent straight to a persona's bot.
    #[serde(rename = "telegram-1:1", alias = "telegram-direct")]
    TelegramDirect,
    /// A name/mention/reply-elected message in the family Telegram group.
    TelegramGroup,
    /// The kiosk / web chat pane (`/conversation/send`).
    Web,
    /// A chat with one helper on the website (`/thread/send`). The chat id is the website's own.
    #[serde(rename = "web-1:1")]
    WebDirect,
}

impl OriginChannel {
    /// Stable label for logs, the `--dry-run` seam, and the stored tag.
    pub fn label(self) -> &'static str {
        match self {
            OriginChannel::TelegramDirect => "telegram-1:1",
            OriginChannel::TelegramGroup => "telegram-group",
            OriginChannel::Web => "web",
            OriginChannel::WebDirect => "web-1:1",
        }
    }

    /// Whether only that person can read along.
    pub fn is_private(self) -> bool {
        matches!(self, Self::TelegramDirect | Self::WebDirect)
    }

    fn from_label(label: &str) -> Option<Self> {
        use OriginChannel::*;
        let mut all = [TelegramDirect, TelegramGroup, Web, WebDirect].into_iter();
        all.find(|c| c.label() == label)
    }
}

/// Where a conversationally-created task came from: enough to close the loop back to the
/// human who asked, in the voice that answered.
///
/// Deliberately shadows `worksgood::graph::TaskOrigin`, which records which *actor* added a
/// task and is untouched by Casa.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskOrigin {
    pub channel: OriginChannel,
    /// A Telegram chat id (1:1 or group), or a web session id.
    pub chat_id: String,
    /// Display name of the human who asked. Empty when unknown.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub requester: String,
    /// The composing persona's roster name / agent id.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub persona: String,
    /// The bot the persona speaks through, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
}

impl TaskOrigin {
    pub fn new(
        channel: OriginChannel,
        chat_id: impl Into<String>,
        requester: impl Into<String>,
        persona: impl Into<String>,
        bot_id: Option<String>,
    ) -> Self {
        Self {
            channel,
            chat_id: chat_id.into(),
            requester: requester.into(),
            persona: persona.into(),
            bot_id,
        }
    }
}

/// One tappable answer a task offers its human.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskChoice {
    /// Stable, short identifier used in the `<task_id>#<key>` callback token.
    pub key: String,
    /// Human-facing button text (also the reply body recorded when tapped).
    pub label: String,
}

impl TaskChoice {
    /// Build a choice, deriving a slug `key` from `label` when `key` is empty.
    pub fn new(key: impl Into<String>, label: impl Into<String>) -> Self {
        let label = label.into();
        let key = key.into();
        let key = if key.is_empty() {
            slugify_choice_key(&label)
        } else {
            key
        };
        Self { key, label }
    }

    /// `[Looks good]` / `[Change something]`.
    pub fn confirmation_pair() -> Vec<TaskChoice> {
        vec![
            TaskChoice::new("looks_good", "Looks good"),
            TaskChoice::new("change_something", "Change something"),
        ]
    }
}

/// The tag that carries one choice on a task.
pub fn choice_tag(choice: &TaskChoice) -> String {
    format!("{CHOICE}{}={}", choice.key, choice.label)
}

/// Slugify a button label into a stable callback key: lowercase, non-alphanumerics collapsed
/// to `_`, trimmed. Keeps tokens `#`/`:`/`=`-free so no split of them is ever ambiguous.
pub fn slugify_choice_key(label: &str) -> String {
    let mut out = String::new();
    let mut prev_us = false;
    for c in label.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            prev_us = false;
        } else if !prev_us && !out.is_empty() {
            out.push('_');
            prev_us = true;
        }
    }
    while out.ends_with('_') {
        out.pop();
    }
    out
}

/// The household facts on a stock WG task.
pub trait HouseholdTask: Sized {
    fn family_origin(&self) -> Option<TaskOrigin>;
    fn set_family_origin(&mut self, origin: &TaskOrigin);
    fn is_chat_turn(&self) -> bool;
    fn choices(&self) -> Vec<TaskChoice>;
    fn set_choices(&mut self, choices: &[TaskChoice]);

    fn with_family_origin(mut self, origin: &TaskOrigin) -> Self {
        self.set_family_origin(origin);
        self
    }
}

impl HouseholdTask for Task {
    fn family_origin(&self) -> Option<TaskOrigin> {
        let value = |prefix: &str| self.tags.iter().find_map(|t| t.strip_prefix(prefix));
        Some(TaskOrigin {
            channel: OriginChannel::from_label(value(CHANNEL)?)?,
            chat_id: value(CHAT)?.to_string(),
            requester: value(REQUESTER).unwrap_or_default().to_string(),
            persona: value(PERSONA).unwrap_or_default().to_string(),
            bot_id: value(BOT).map(str::to_string),
        })
    }

    fn set_family_origin(&mut self, origin: &TaskOrigin) {
        self.tags.retain(|t| {
            ![CHANNEL, CHAT, REQUESTER, PERSONA, BOT]
                .iter()
                .any(|p| t.starts_with(p))
        });
        self.tags
            .push(format!("{CHANNEL}{}", origin.channel.label()));
        self.tags.push(format!("{CHAT}{}", origin.chat_id));
        for (prefix, value) in [(REQUESTER, &origin.requester), (PERSONA, &origin.persona)] {
            if !value.is_empty() {
                self.tags.push(format!("{prefix}{value}"));
            }
        }
        if let Some(bot) = &origin.bot_id {
            self.tags.push(format!("{BOT}{bot}"));
        }
    }

    fn is_chat_turn(&self) -> bool {
        self.tags.iter().any(|t| t == CHAT_TURN)
    }

    fn choices(&self) -> Vec<TaskChoice> {
        self.tags
            .iter()
            .filter_map(|t| t.strip_prefix(CHOICE)?.split_once('='))
            .map(|(key, label)| TaskChoice {
                key: key.to_string(),
                label: label.to_string(),
            })
            .collect()
    }

    fn set_choices(&mut self, choices: &[TaskChoice]) {
        self.tags.retain(|t| !t.starts_with(CHOICE));
        self.tags.extend(choices.iter().map(choice_tag));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn origin() -> TaskOrigin {
        TaskOrigin::new(
            OriginChannel::TelegramGroup,
            "-100",
            "Ana = cook",
            "otto",
            Some("otto".into()),
        )
    }

    /// The whole reason this lives in tags: it must survive a save by STOCK WG, which is
    /// what silently erased the old fields.
    #[test]
    fn household_facts_survive_a_stock_wg_save_and_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("graph.jsonl");
        let mut task = Task {
            id: "t".into(),
            title: "T".into(),
            ..Default::default()
        };
        task.tags.push("meals".into());
        task.set_family_origin(&origin());
        task.set_choices(&TaskChoice::confirmation_pair());
        let mut graph = WorkGraph::new();
        graph.add_node(Node::Task(task));
        worksgood::parser::save_graph(&graph, &path).unwrap();
        let back = worksgood::parser::load_graph(&path).unwrap();
        worksgood::parser::save_graph(&back, &path).unwrap();
        let back = worksgood::parser::load_graph(&path).unwrap();
        let task = back.get_task("t").unwrap();
        assert_eq!(task.family_origin(), Some(origin()));
        assert_eq!(task.choices(), TaskChoice::confirmation_pair());
        assert!(
            task.tags.contains(&"meals".to_string()),
            "an unrelated tag was lost"
        );
    }

    #[test]
    fn a_task_nobody_in_the_family_asked_for_has_no_origin() {
        let mut task = Task::default();
        task.tags.push("casa:channel=carrier-pigeon".into());
        task.tags.push("casa:chat=1".into());
        assert_eq!(
            task.family_origin(),
            None,
            "an unknown channel must not be guessed at"
        );
        assert_eq!(Task::default().family_origin(), None);
        assert!(Task::default().choices().is_empty());
    }

    #[test]
    fn setting_twice_replaces_rather_than_accumulates() {
        let mut task = Task::default();
        task.set_family_origin(&origin());
        let second = TaskOrigin::new(OriginChannel::Web, "w", "", "nora", None);
        task.set_family_origin(&second);
        assert_eq!(task.family_origin(), Some(second));
        task.set_choices(&TaskChoice::confirmation_pair());
        task.set_choices(&[TaskChoice::new("", "Yes, please!")]);
        assert_eq!(
            task.choices(),
            vec![TaskChoice::new("yes_please", "Yes, please!")]
        );
    }
}
