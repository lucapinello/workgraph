//! Matching a person's answer to the task that waits for it.
//!
//! WG itself parks a task that is assigned to a person, and finishes it once a message from them
//! arrives. [`crate::house::questions`] asks them. This is the part in between: a tap or a message
//! comes in from Telegram, and it has to land on the right task, from the right person.

use crate::graph::HouseholdTask;
use std::collections::HashSet;
use std::path::Path;

use anyhow::Result;

use crate::graph::Task;
use crate::notify::config::NotifyConfig;
use crate::notify::telegram::TelegramConfig;
use worksgood::agency::{self, Agent, TelegramBindingMap};
use worksgood::messages;

use crate::house::questions::waits_for_person;

/// Separator between the task id and the button key in a generic inline-button
/// callback token (`<task_id>#<key>`). Replaces the legacy hard-coded
/// `<verb>:<task>` scheme so any task can route its own buttons back to itself
/// without the listener knowing the verbs in advance (R18).
pub const BUTTON_TOKEN_SEP: char = '#';

/// Build the generic callback token for a task's choice: `<task_id>#<key>`.
pub fn button_token(task_id: &str, choice_key: &str) -> String {
    format!("{task_id}{BUTTON_TOKEN_SEP}{choice_key}")
}

/// Parse a generic inline-button callback token into `(task_id, button_key)`.
///
/// Splits on the FIRST `#` only, so a task id may itself contain no `#` (task
/// ids are slugs) while the key is whatever follows. Returns `None` for tokens
/// that carry no separator (e.g. the legacy `<verb>:<task>` form), letting the
/// caller fall back to legacy handling.
pub fn parse_button_token(token: &str) -> Option<(&str, &str)> {
    token
        .split_once(BUTTON_TOKEN_SEP)
        .filter(|(task, key)| !task.is_empty() && !key.is_empty())
}

/// Text embedded in the park log entry. `evaluate_waiting_tasks` derives a
/// task's `wait_started` timestamp from the most recent log line containing
/// "Agent parked", so reusing that phrase makes the human-input clock start
/// at the moment we park — only replies newer than this count.
pub(crate) const PARK_LOG_MARKER: &str = "Agent parked: awaiting human input";

/// Load notify config, preferring the project-local `notify.toml` next to the
/// graph, then the standard `.wg/notify.toml` / global lookup.
fn load_notify_config(dir: &Path) -> Result<Option<NotifyConfig>> {
    let local = dir.join("notify.toml");
    if local.exists() {
        return Ok(Some(NotifyConfig::load_from(&local)?));
    }
    NotifyConfig::load(dir.parent())
}

/// The result of routing an inbound human reply through sender authorization.
///
/// The distinction matters for the listener: a [`Rejected`](Self::Rejected)
/// reply is a *security* event (an unproven sender tried to answer for a human)
/// and is logged with its reason, whereas [`NoWaitingTask`](Self::NoWaitingTask)
/// is the benign "your reply arrived but nothing was waiting" case. The reason
/// string is log-only — never surfaced verbatim to the sender — so it does not
/// leak which humans exist or which tasks are parked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InboundReplyOutcome {
    /// The reply was authorized and recorded on this task id.
    Recorded(String),
    /// The sender proved their confirmed binding, but the human they are bound
    /// to had no parked task awaiting a reply — nothing to record.
    NoWaitingTask,
    /// The sender is a confirmed human, but the receiving bot fronts an AI
    /// persona (not the human this sender is bound to). This is the ordinary
    /// Casa case — a confirmed human simply chatting in a group an AI persona's
    /// bot also listens on — so it is NOT a parked-task reply and is expected to
    /// fall through to the conversation composer. It is benign, distinct from a
    /// [`Rejected`](Self::Rejected) security event, so the listener can log it
    /// neutrally instead of crying wolf on every normal message. Carries the
    /// persona's DISPLAY NAME (never the raw agent id/hash).
    NotParkedReply { persona: String },
    /// The reply was rejected before recording. The string is a log-only
    /// reason (unrecognized/unconfirmed sender, or a sender answering for a
    /// human they are not bound to).
    Rejected(String),
}

/// Route an inbound human reply (delivered by a notification listener) onto the
/// awaiting-human task it answers, recording it as a message (R13). This is the
/// "awaiting-human task router" that `src/notify/telegram.rs` deferred.
///
/// # Sender authorization (PR #51 hardening)
///
/// Recording a message on a parked task is exactly what satisfies its
/// `WaitCondition::HumanInput` and completes it — so *who* is allowed to record
/// that message is a security boundary. The earlier tail authorized on the
/// receiving bot's binding plus "freshest waiting task", which let **any**
/// non-command sender visible to a (shared) bot be recorded as the assigned
/// human's reply. This function instead proves the sender against the
/// **confirmed** Telegram binding (`TelegramBindingMap`, R21/R22) for the human
/// the task is assigned to:
///
/// 1. The inbound `sender` must have a binding, and it must be `confirmed`
///    (the `YES` handshake completed). An unknown or unconfirmed sender is
///    [`Rejected`](InboundReplyOutcome::Rejected).
/// 2. The reply is only eligible for tasks assigned to *that binding's* human
///    agent — not any human, and not the freshest ask across all humans. A
///    sender confirmed for human A therefore cannot answer human B's task.
/// 3. Defense in depth: if the receiving bot fronts a specific agent, it must
///    be the same human the sender is bound to (a confirmed sender for A may
///    not answer through B's dedicated bot).
///
/// Among the authorized human's parked tasks the freshest (newest park time)
/// wins, matching the coordinator's `HumanInput` completion path.
pub fn route_inbound_reply(
    dir: &Path,
    channel_type: &str,
    sender: &str,
    sender_username: Option<&str>,
    body: &str,
) -> InboundReplyOutcome {
    let graph = match worksgood::parser::load_graph(&crate::commands::graph_path(dir)) {
        Ok(g) => g,
        Err(e) => return InboundReplyOutcome::Rejected(format!("failed to load graph: {e}")),
    };
    let agency_dir = dir.join("agency");
    let agents_dir = agency_dir.join("cache/agents");
    let agents = agency::load_all_agents_or_warn(&agents_dir);

    let human_ids: HashSet<&str> = agents
        .iter()
        .filter(|a| a.is_human())
        .map(|a| a.id.as_str())
        .collect();
    if human_ids.is_empty() {
        return InboundReplyOutcome::NoWaitingTask;
    }

    // Authorization: the sender must prove a CONFIRMED binding. The bound
    // agent id — not "any human" or the freshest ask — is the only human this
    // reply may answer for. Resolution uses the SAME `matches_sender(id,
    // username)` identity contract as `apply_confirmation` (via
    // `find_by_sender`): a numeric binding matches the stable `from.id`, a
    // `@handle` binding matches `from.username`. A live inbound reply always
    // arrives as a numeric `sender` (`from.id`) plus an optional
    // `sender_username`, so a handle binding that was confirmed on `YES` must
    // also route the subsequent numeric-sender replies — equality-only keying
    // on `sender` would confirm the handshake and then reject every real reply.
    let bindings = TelegramBindingMap::load(&agency_dir).unwrap_or_default();
    let authorized_agent = match bindings.find_by_sender(sender, sender_username) {
        None => {
            return InboundReplyOutcome::Rejected(format!(
                "unrecognized sender '{sender}': no confirmed Telegram binding"
            ));
        }
        Some(b) if !b.confirmed => {
            return InboundReplyOutcome::Rejected(format!(
                "sender '{sender}' is bound to '{}' but has not confirmed (YES handshake pending)",
                b.agent_id
            ));
        }
        Some(b) => b.agent_id.clone(),
    };

    // The bound agent must actually be a live human agent — a stale binding to
    // a removed/AI agent must not authorize anything.
    if !human_ids.contains(authorized_agent.as_str()) {
        return InboundReplyOutcome::Rejected(format!(
            "sender '{sender}' is bound to '{authorized_agent}', which is not a known human agent"
        ));
    }

    // Defense in depth: a per-human bot must front the same human the sender is
    // bound to. (Shared/default bots front no specific agent and skip this.)
    if let Some(bound) = bound_agent_for_channel(dir, channel_type, &agents) {
        if bound != authorized_agent {
            // The receiving bot fronts an agent OTHER than the human this sender
            // is bound to. Two very different situations land here:
            //
            //  - It fronts a DIFFERENT HUMAN: a genuine mis-route / spoof — a
            //    confirmed sender for human A trying to answer through human B's
            //    dedicated bot. That stays a clearly-logged security event.
            //
            //  - It fronts an AI PERSONA (the common Casa case): a confirmed
            //    human simply chatting in a group an AI persona's bot also
            //    listens on. This is NOT a parked-task reply and is expected to
            //    fall through to the conversation composer. Reporting it as
            //    `Rejected` cried wolf on every ordinary message, so it gets a
            //    benign outcome carrying the persona's display name.
            if human_ids.contains(bound.as_str()) {
                return InboundReplyOutcome::Rejected(format!(
                    "sender '{sender}' (bound to '{authorized_agent}') arrived on a bot fronting human '{bound}'"
                ));
            }
            // `bound_agent_for_channel` only returns an id that matched a loaded
            // agent, so the name lookup below resolves; fall back to the id only
            // defensively (a concurrently-removed persona).
            let persona = agents
                .iter()
                .find(|a| a.id == bound)
                .map(|a| a.name.clone())
                .unwrap_or(bound);
            return InboundReplyOutcome::NotParkedReply { persona };
        }
    }

    // Only the authorized human's own parked tasks are eligible; freshest wins.
    let target = graph
        .tasks()
        .filter(|t| waits_for_person(t))
        .filter(|t| t.agent.as_deref() == Some(authorized_agent.as_str()))
        .max_by_key(|t| park_time(t));

    let task_id = match target {
        Some(t) => t.id.clone(),
        None => return InboundReplyOutcome::NoWaitingTask,
    };

    match messages::send_message(dir, &task_id, body, sender, "normal") {
        Ok(_) => InboundReplyOutcome::Recorded(task_id),
        Err(e) => {
            InboundReplyOutcome::Rejected(format!("failed to record reply on '{task_id}': {e}"))
        }
    }
}

/// Route a generic inline-button callback (`<task_id>#<key>`) back to its
/// originating task (R18), recording the chosen option as the human's reply.
///
/// This is the button analogue of [`route_inbound_reply`]: where a typed reply
/// lands on the *freshest* awaiting-human task, a button tap carries its target
/// task id in the callback token, so it routes to that exact task. The button
/// `key` is resolved to the task's declared [`TaskChoice`] and that choice's
/// `label` is recorded as an inbound message — identical to what a typed reply
/// would do, so the coordinator's next tick completes the task and writes the
/// label as a reply-to-artifact for every declared deliverable.
///
/// Returns `(task_id, chosen_label)` on success. Returns `None` when the token
/// is not a `#`-form button token (the caller then falls back to legacy
/// `<verb>:<task>` handling), the task no longer waits for anybody, or `key` matches
/// no declared choice (a stale button whose choice was removed).
pub fn route_button_callback(dir: &Path, token: &str, sender: &str) -> Option<(String, String)> {
    let (task_id, key) = parse_button_token(token)?;
    let graph = worksgood::parser::load_graph(&crate::commands::graph_path(dir)).ok()?;
    let task = graph.get_task(task_id).filter(|t| waits_for_person(t))?;
    let label = task
        .choices()
        .iter()
        .find(|c| c.key == key)
        .map(|c| c.label.clone())?;
    messages::send_message(dir, task_id, &label, sender, "normal").ok()?;
    Some((task_id.to_string(), label))
}

/// The park timestamp for ordering candidate tasks — the most recent park log
/// entry, falling back to `created_at`, then the empty string.
fn park_time(task: &Task) -> String {
    task.log
        .iter()
        .rev()
        .find(|l| l.message.contains(PARK_LOG_MARKER))
        .map(|l| l.timestamp.clone())
        .or_else(|| task.created_at.clone())
        .unwrap_or_default()
}

/// Resolve which human agent id (if any) a receiving bot fronts, from the
/// telegram multi-bot config. `channel_type` is "telegram" (the legacy/default
/// bot) or "telegram:<bot_id>". The bot's `agent_id` binding is matched against
/// each human agent's workgraph id OR name.
fn bound_agent_for_channel(dir: &Path, channel_type: &str, agents: &[Agent]) -> Option<String> {
    let notify_config = load_notify_config(dir).ok().flatten()?;
    let tg = TelegramConfig::from_notify_config(&notify_config).ok()?;

    let want_bot_id = channel_type.strip_prefix("telegram:").unwrap_or("default");
    let binding = tg
        .all_bots()
        .into_iter()
        .find(|(id, _)| id == want_bot_id)
        .and_then(|(_, cfg)| cfg.agent_id)?;

    agents
        .iter()
        .find(|a| a.id == binding || a.name.eq_ignore_ascii_case(&binding))
        .map(|a| a.id.clone())
}

/// What WG's service does with a task for a person: leave it waiting for them.
#[cfg(test)]
pub(crate) fn park_for_test(graph: &mut crate::graph::WorkGraph) {
    use crate::graph::{Status, WaitCondition, WaitSpec};
    let people = |t: &Task| t.agent.as_deref().is_some_and(|a| a.starts_with("human-"));
    for id in graph
        .tasks()
        .filter(|t| people(t))
        .map(|t| t.id.clone())
        .collect::<Vec<_>>()
    {
        let task = graph.get_task_mut(&id).unwrap();
        task.status = Status::Waiting;
        task.wait_condition = Some(WaitSpec::All(vec![WaitCondition::HumanInput]));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{Node, Status, TaskChoice, WorkGraph};
    use worksgood::agency::PerformanceRecord;

    fn write_human_agent(dir: &Path, id: &str, name: &str) {
        let agents_dir = dir.join("agency").join("cache/agents");
        std::fs::create_dir_all(&agents_dir).unwrap();
        let agent = Agent {
            id: id.to_string(),
            role_id: "human".to_string(),
            tradeoff_id: "default".to_string(),
            name: name.to_string(),
            performance: PerformanceRecord::default(),
            lineage: Default::default(),
            capabilities: vec![],
            rate: None,
            capacity: None,
            trust_level: Default::default(),
            contact: None,
            // matrix / email / shell mark a human operator (is_human_executor).
            executor: "shell".to_string(),
            preferred_model: None,
            preferred_provider: None,
            deployment_history: vec![],
            attractor_weight: 0.5,
            staleness_flags: vec![],
        };
        agency::save_agent(&agent, &agents_dir).unwrap();
    }

    fn ready_task(id: &str, agent: Option<&str>) -> Task {
        Task {
            id: id.to_string(),
            title: id.to_string(),
            status: Status::Open,
            agent: agent.map(String::from),
            ..Default::default()
        }
    }

    /// Write a Telegram binding into the agency store for the router's auth
    /// check. `confirmed` toggles whether the `YES` handshake completed.
    fn write_binding(dir: &Path, telegram_user: &str, agent_id: &str, name: &str, confirmed: bool) {
        use worksgood::agency::TelegramBinding;
        let agency_dir = dir.join("agency");
        let mut map = TelegramBindingMap::load(&agency_dir).unwrap_or_default();
        let mut b = TelegramBinding::new(
            telegram_user,
            agent_id,
            name,
            None,
            "2026-07-10T12:00:00Z".parse().unwrap(),
        );
        if confirmed {
            b.confirmed = true;
            b.confirmed_at = Some("2026-07-10T12:03:00Z".parse().unwrap());
        }
        map.add(b).unwrap();
        map.save(&agency_dir).unwrap();
    }

    /// Park a human task and persist the graph so `route_inbound_reply` (which
    /// loads from disk) can see it.
    fn park_and_persist(graph: &mut WorkGraph, dir: &Path) {
        park_for_test(graph);
        worksgood::parser::save_graph(graph, crate::commands::graph_path(dir)).unwrap();
    }

    #[test]
    fn route_inbound_reply_records_message_on_parked_human_task() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        write_human_agent(dir, "human-clara", "Clara");
        // Clara was onboarded by @handle (#49): the confirmed binding is keyed
        // on the handle "clara", NOT a numeric id. DISTINCT id vs handle values
        // below so a value-equality lookup cannot masquerade as correct.
        write_binding(dir, "clara", "human-clara", "Clara", true);

        let mut graph = WorkGraph::new();
        graph.add_node(Node::Task(ready_task("groceries", Some("human-clara"))));
        park_and_persist(&mut graph, dir);

        // Live-shaped inbound: a shared bot delivers the reply as the canonical
        // numeric `from.id` "78901234" (which never equals the stored handle)
        // plus `from.username` "clara". Equality-only `find_by_user(sender)`
        // would reject this; `matches_sender` routes it on the username.
        let routed = route_inbound_reply(
            dir,
            "telegram",
            "78901234",
            Some("clara"),
            "eggs, milk, bread",
        );

        assert_eq!(
            routed,
            InboundReplyOutcome::Recorded("groceries".to_string())
        );
        let msgs = messages::list_messages(dir, "groceries").unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].body, "eggs, milk, bread");
        assert_eq!(msgs[0].sender, "78901234");
        // The recorded message is a non-agent message, so it satisfies
        // WaitCondition::HumanInput on the next coordinator tick.
        assert!(!msgs[0].sender.starts_with("agent-"));
    }

    #[test]
    fn route_inbound_reply_rejects_spoofed_sender() {
        // A sender with NO binding must not be recorded as the human's reply,
        // even though a matching parked task exists (the shared-bot spoof:
        // any sender visible to the bot could answer for the human).
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        write_human_agent(dir, "human-clara", "Clara");
        write_binding(dir, "clara", "human-clara", "Clara", true);

        let mut graph = WorkGraph::new();
        graph.add_node(Node::Task(ready_task("groceries", Some("human-clara"))));
        park_and_persist(&mut graph, dir);

        // Live-shaped spoof: a different person arrives with numeric id "424242"
        // and username "mallory" — neither matches Clara's handle binding.
        let routed = route_inbound_reply(
            dir,
            "telegram",
            "424242",
            Some("mallory"),
            "eggs, milk, bread",
        );

        match routed {
            InboundReplyOutcome::Rejected(reason) => {
                assert!(
                    reason.contains("424242"),
                    "reason names the sender: {reason}"
                );
            }
            other => panic!("spoofed sender must be Rejected, got {other:?}"),
        }
        // Crucially, nothing was recorded on the task.
        let msgs = messages::list_messages(dir, "groceries").unwrap_or_default();
        assert!(
            msgs.is_empty(),
            "no message may be recorded for a spoofed sender"
        );
    }

    #[test]
    fn route_inbound_reply_rejects_wrong_task_for_confirmed_sender() {
        // A mismatch: a sender confirmed for human A must not answer
        // human B's parked task, even on a shared bot picking the freshest ask.
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        write_human_agent(dir, "human-clara", "Clara");
        write_human_agent(dir, "human-jonas", "Jonas");
        // Only Jonas is confirmed here.
        write_binding(dir, "jonas", "human-jonas", "Jonas", true);

        let mut graph = WorkGraph::new();
        // The only parked task is Clara's — Jonas has none.
        graph.add_node(Node::Task(ready_task("groceries", Some("human-clara"))));
        park_and_persist(&mut graph, dir);

        // Jonas (confirmed via his handle) replies from his numeric id "700100",
        // but nothing is his to answer.
        let routed = route_inbound_reply(
            dir,
            "telegram",
            "700100",
            Some("jonas"),
            "eggs, milk, bread",
        );

        assert_eq!(
            routed,
            InboundReplyOutcome::NoWaitingTask,
            "confirmed sender with no parked task of their own must not land on another human's task"
        );
        let msgs = messages::list_messages(dir, "groceries").unwrap_or_default();
        assert!(
            msgs.is_empty(),
            "Clara's task must not receive Jonas's reply"
        );
    }

    #[test]
    fn route_inbound_reply_confirmed_sender_lands_only_on_own_task() {
        // Two humans, each with a parked task; a shared bot. The confirmed
        // sender's reply must land on THEIR task, not the freshest across all.
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        write_human_agent(dir, "human-clara", "Clara");
        write_human_agent(dir, "human-jonas", "Jonas");
        write_binding(dir, "clara", "human-clara", "Clara", true);
        write_binding(dir, "jonas", "human-jonas", "Jonas", true);

        let mut graph = WorkGraph::new();
        graph.add_node(Node::Task(ready_task(
            "clara-groceries",
            Some("human-clara"),
        )));
        graph.add_node(Node::Task(ready_task("jonas-repairs", Some("human-jonas"))));
        park_and_persist(&mut graph, dir);

        // Jonas's numeric id "700100" + username "jonas" resolves to his handle
        // binding; the reply must land on his task, not the freshest across all.
        let routed =
            route_inbound_reply(dir, "telegram", "700100", Some("jonas"), "fixed the sink");

        assert_eq!(
            routed,
            InboundReplyOutcome::Recorded("jonas-repairs".to_string())
        );
        // Jonas's reply landed on Jonas's task only.
        assert_eq!(
            messages::list_messages(dir, "jonas-repairs").unwrap().len(),
            1
        );
        assert!(
            messages::list_messages(dir, "clara-groceries")
                .unwrap_or_default()
                .is_empty(),
            "Clara's task is untouched by Jonas's reply"
        );
    }

    #[test]
    fn route_inbound_reply_rejects_unconfirmed_binding() {
        // A bound but UNCONFIRMED sender (never completed the YES handshake)
        // must be rejected — a pending onboarding is not authorization.
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        write_human_agent(dir, "human-clara", "Clara");
        write_binding(dir, "clara", "human-clara", "Clara", false);

        let mut graph = WorkGraph::new();
        graph.add_node(Node::Task(ready_task("groceries", Some("human-clara"))));
        park_and_persist(&mut graph, dir);

        // Numeric id "78901234" + username "clara" resolves to Clara's handle
        // binding, but it never completed the YES handshake.
        let routed = route_inbound_reply(
            dir,
            "telegram",
            "78901234",
            Some("clara"),
            "eggs, milk, bread",
        );

        match routed {
            InboundReplyOutcome::Rejected(reason) => {
                assert!(
                    reason.contains("confirm"),
                    "reason cites the missing confirmation: {reason}"
                );
            }
            other => panic!("unconfirmed sender must be Rejected, got {other:?}"),
        }
        assert!(
            messages::list_messages(dir, "groceries")
                .unwrap_or_default()
                .is_empty()
        );
    }

    /// Write an AI persona agent (native executor ⇒ `is_human()` is false) that
    /// a per-agent Telegram bot fronts (e.g. "otto"). `id` may be a hash-shaped
    /// agent id; `name` is the persona display name.
    fn write_persona_agent(dir: &Path, id: &str, name: &str) {
        let agents_dir = dir.join("agency").join("cache/agents");
        std::fs::create_dir_all(&agents_dir).unwrap();
        let agent = Agent {
            id: id.to_string(),
            role_id: "concierge".to_string(),
            tradeoff_id: "default".to_string(),
            name: name.to_string(),
            performance: PerformanceRecord::default(),
            lineage: Default::default(),
            capabilities: vec![],
            rate: None,
            capacity: None,
            trust_level: Default::default(),
            contact: None,
            executor: "native".to_string(),
            preferred_model: None,
            preferred_provider: None,
            deployment_history: vec![],
            attractor_weight: 0.5,
            staleness_flags: vec![],
        };
        agency::save_agent(&agent, &agents_dir).unwrap();
    }

    /// Write a `notify.toml` next to the graph with a single per-agent bot that
    /// fronts `agent_id`, so `bound_agent_for_channel(dir, "telegram:<bot>", …)`
    /// resolves to that agent.
    fn write_persona_bot(dir: &Path, bot: &str, agent_id: &str) {
        std::fs::write(
            dir.join("notify.toml"),
            format!(
                "[telegram.bots.{bot}]\n\
                 bot_token = \"111:AAA\"\n\
                 chat_id = \"-100777\"\n\
                 agent_id = \"{agent_id}\"\n"
            ),
        )
        .unwrap();
    }

    /// The misleading-noise fix. A confirmed human's ordinary group message that
    /// arrives on a bot fronting an AI PERSONA (not a parked-task reply) must
    /// resolve to the benign `NotParkedReply` carrying the persona DISPLAY NAME
    /// — never a security `Rejected`, and never the raw agent id/hash. This is
    /// the fall-through the listener logs neutrally instead of "Rejected reply".
    #[test]
    fn route_inbound_reply_persona_bot_is_benign_not_parked_reply() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        write_human_agent(dir, "human-theo", "Theo");
        // A hash-shaped persona id proves the outcome carries the NAME, not id.
        write_persona_agent(dir, "agent-a1b2c3d4", "Otto");
        write_binding(dir, "theo-1", "human-theo", "Theo", true);
        write_persona_bot(dir, "otto", "agent-a1b2c3d4");

        // No parked task; persist an empty graph the router loads from disk.
        worksgood::parser::save_graph(&WorkGraph::new(), crate::commands::graph_path(dir)).unwrap();

        let routed = route_inbound_reply(
            dir,
            "telegram:otto",
            "theo-1",
            Some("theo-1"),
            "morning everyone!",
        );

        match routed {
            InboundReplyOutcome::NotParkedReply { persona } => {
                assert_eq!(persona, "Otto", "carries the persona display name");
                assert!(
                    !persona.contains("agent-"),
                    "must never surface the raw agent hash: {persona}"
                );
            }
            other => panic!("persona-bot message must be benign NotParkedReply, got {other:?}"),
        }
    }

    /// Do NOT weaken the genuine mis-route path: a confirmed sender for human A
    /// arriving on a bot dedicated to a DIFFERENT HUMAN B is still a security
    /// `Rejected`, logged clearly with both names.
    #[test]
    fn route_inbound_reply_wrong_human_bot_still_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        write_human_agent(dir, "human-theo", "Theo");
        write_human_agent(dir, "human-clara", "Clara");
        write_binding(dir, "theo-1", "human-theo", "Theo", true);
        // A per-human bot dedicated to Clara, not Theo.
        write_persona_bot(dir, "clara", "human-clara");

        worksgood::parser::save_graph(&WorkGraph::new(), crate::commands::graph_path(dir)).unwrap();

        let routed = route_inbound_reply(
            dir,
            "telegram:clara",
            "theo-1",
            Some("theo-1"),
            "answer for clara",
        );

        match routed {
            InboundReplyOutcome::Rejected(reason) => {
                assert!(
                    reason.contains("human-theo") && reason.contains("human-clara"),
                    "genuine mis-route names both humans clearly: {reason}"
                );
            }
            other => panic!("a bot fronting a DIFFERENT human must stay Rejected, got {other:?}"),
        }
    }

    #[test]
    fn route_inbound_reply_handle_binding_rejects_wrong_username() {
        // Live-shaped wrong-human via the handle path (#49 parity): a confirmed
        // HANDLE binding must reject an inbound whose username is someone else,
        // even though the numeric id is equally unknown. Guards against a router
        // that mistakenly matched on the numeric id or ignored the username.
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        write_human_agent(dir, "human-clara", "Clara");
        // Clara onboarded by handle "clara"; confirmed.
        write_binding(dir, "clara", "human-clara", "Clara", true);

        let mut graph = WorkGraph::new();
        graph.add_node(Node::Task(ready_task("groceries", Some("human-clara"))));
        park_and_persist(&mut graph, dir);

        // A different person: numeric id "555000" + username "mallory".
        let routed = route_inbound_reply(
            dir,
            "telegram",
            "555000",
            Some("mallory"),
            "eggs, milk, bread",
        );

        match routed {
            InboundReplyOutcome::Rejected(_) => {}
            other => panic!("wrong username on a handle binding must be Rejected, got {other:?}"),
        }
        assert!(
            messages::list_messages(dir, "groceries")
                .unwrap_or_default()
                .is_empty(),
            "Clara's task must not receive a reply from the wrong username"
        );
    }

    #[test]
    fn route_inbound_reply_numeric_binding_matches_on_id_ignoring_username() {
        // The other half of the `matches_sender` contract: a binding keyed on a
        // NUMERIC id authorizes on the stable `from.id` and is indifferent to
        // the mutable `from.username`. DISTINCT id vs username values so the
        // test cannot pass by accidental string equality.
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        write_human_agent(dir, "human-clara", "Clara");
        // Onboarded by stable numeric id, confirmed.
        write_binding(dir, "78901234", "human-clara", "Clara", true);

        let mut graph = WorkGraph::new();
        graph.add_node(Node::Task(ready_task("groceries", Some("human-clara"))));
        park_and_persist(&mut graph, dir);

        // Inbound carries the matching numeric id but a since-changed username;
        // the numeric binding must still authorize on the id alone.
        let routed = route_inbound_reply(
            dir,
            "telegram",
            "78901234",
            Some("clara_new_handle"),
            "eggs, milk, bread",
        );

        assert_eq!(
            routed,
            InboundReplyOutcome::Recorded("groceries".to_string()),
            "a numeric binding must match the stable id regardless of username"
        );
    }

    // ----- R18: generic inline-button -> task routing -----------------------

    fn confirm_task(id: &str, agent: Option<&str>) -> Task {
        let mut t = ready_task(id, agent);
        t.set_choices(&TaskChoice::confirmation_pair());
        t
    }

    #[test]
    fn button_token_round_trips() {
        let tok = button_token("2026-w29-plan", "looks_good");
        assert_eq!(tok, "2026-w29-plan#looks_good");
        assert_eq!(
            parse_button_token(&tok),
            Some(("2026-w29-plan", "looks_good"))
        );
    }

    #[test]
    fn parse_button_token_rejects_legacy_and_malformed() {
        // Legacy `<verb>:<task>` carries no `#`, so the caller falls back.
        assert_eq!(parse_button_token("approve:my-task"), None);
        assert_eq!(parse_button_token("no-separator"), None);
        // Empty task or empty key are both rejected.
        assert_eq!(parse_button_token("#key"), None);
        assert_eq!(parse_button_token("task#"), None);
        // Only the FIRST `#` splits, so a key may itself contain `#`.
        assert_eq!(parse_button_token("t#a#b"), Some(("t", "a#b")));
    }

    #[test]
    fn slugify_choice_key_is_short_and_stable() {
        assert_eq!(crate::graph::slugify_choice_key("Looks good"), "looks_good");
        assert_eq!(
            crate::graph::slugify_choice_key("Change something!"),
            "change_something"
        );
        assert_eq!(crate::graph::slugify_choice_key("  Yes / No  "), "yes_no");
        // TaskChoice::new derives the key when one isn't supplied.
        assert_eq!(
            TaskChoice::new("", "Change something").key,
            "change_something"
        );
    }

    #[test]
    fn button_callback_routes_to_originating_task_and_records_choice() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        write_human_agent(dir, "human-theo", "Theo");

        let mut graph = WorkGraph::new();
        graph.add_node(Node::Task(confirm_task("plan-review", Some("human-theo"))));
        park_and_persist(&mut graph, dir);

        // Theo taps [Looks good]; the callback token routes to THIS task.
        let routed = route_button_callback(dir, "plan-review#looks_good", "theomoretti");
        assert_eq!(
            routed,
            Some(("plan-review".to_string(), "Looks good".to_string()))
        );

        // The chosen option's LABEL (not the key) is recorded as the reply, as a
        // non-agent message that satisfies WaitCondition::HumanInput.
        let msgs = messages::list_messages(dir, "plan-review").unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].body, "Looks good");
        assert_eq!(msgs[0].sender, "theomoretti");
        assert!(!msgs[0].sender.starts_with("agent-"));
    }

    #[test]
    fn button_callback_rejects_unknown_task_and_stale_choice() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        write_human_agent(dir, "human-theo", "Theo");

        let mut graph = WorkGraph::new();
        graph.add_node(Node::Task(confirm_task("plan-review", Some("human-theo"))));
        park_and_persist(&mut graph, dir);

        // Unknown task id -> None, nothing recorded.
        assert_eq!(
            route_button_callback(dir, "ghost#looks_good", "theomoretti"),
            None
        );
        // Known task but a key it never declared (stale button) -> None.
        assert_eq!(
            route_button_callback(dir, "plan-review#delete_everything", "theomoretti"),
            None
        );
        // Legacy `<verb>:<task>` (no `#`) is not a button token here.
        assert_eq!(
            route_button_callback(dir, "approve:plan-review", "theomoretti"),
            None
        );
        assert!(
            messages::list_messages(dir, "plan-review")
                .unwrap()
                .is_empty()
        );
    }
}
