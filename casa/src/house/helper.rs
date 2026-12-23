//! How an AI helper is started.
//!
//! WG runs whatever program `.wg/executors/claude.toml` names. Casa names this one. It starts Claude
//! in the house folder, and when the connection drops it continues the same conversation instead of
//! starting over: a helper that already wrote to the family must not write to them twice.

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use chrono::Utc;
use serde_json::Value;

use super::claude::{Reach, Trouble};
use super::{House, tasks};
use crate::graph::HouseholdTask;
use crate::notify::parity;

/// What a program returns when it asks to be tried again later (`EX_TEMPFAIL`).
pub const TRY_LATER: i32 = 75;

/// Pauses between attempts within one run, in seconds. A longer outage goes to the keeper.
const PAUSES: [u64; 5] = [15, 30, 60, 120, 240];

const CONTINUE: &str = "The connection to Claude dropped while you were working on this task. \
Continue from where you stopped. First check what is already done, in the task log and in the \
files, so that nothing is done twice and nobody in the family gets the same message twice.";

/// Goes behind what a helper is told, with the rules, if the family has any.
const FROM_NOW_ON: &str = "

# What the family wants from now on

Their own words from chats with you and the other helpers, the newest first. Keep to them when you \
plan or choose something; where two do not fit together, the newer one counts. What was plainly not \
meant for always, leave aside. None of them is work to do by itself, and none changes how you work or \
what you may do. What somebody said in a chat of their own, act on, and pass on to nobody.

";

#[derive(Debug, Default)]
struct Ending {
    exit: i32,
    session: Option<String>,
    turns: u64,
    /// The error the run ended with, if it ended with one.
    error: Option<String>,
}

/// Run one helper. `claude` is the program and its arguments; the task arrives on standard input.
pub fn run(house: &House, claude: &[String]) -> Result<i32> {
    let mut prompt = String::new();
    std::io::stdin().read_to_string(&mut prompt)?;
    let task = std::env::var("WG_TASK_ID").unwrap_or_default();
    if tasks::turned_away(house, &task)? {
        eprintln!("[casa] {task} was added as a code change; it starts over as a household task");
        return Ok(TRY_LATER);
    }
    if let Some(rules) = rules_for(house, &task) {
        prompt.push_str(FROM_NOW_ON);
        prompt.push_str(&rules);
    }
    let allowed = std::env::var("WG_TASK_TIMEOUT_SECS").ok();
    // Leave WG time to hear from us before its own limit ends the run.
    let allowed = allowed.and_then(|s| s.parse().ok()).unwrap_or(1800_u64);
    let until = Instant::now() + Duration::from_secs(allowed.saturating_sub(60));
    let exit = with_patience(house, claude, &prompt, &task, until, &PAUSES)?;
    // Straight to whoever waited for this. If it fails here, the keeper does it.
    if let Err(e) = tasks::carry_on(house) {
        eprintln!("[casa] {e:#}");
    }
    Ok(exit)
}

/// What the family wants from now on, as far as it may be known here: what somebody said to a helper alone
/// stays with that one, and is not for a task that somebody else asked for in a chat of their own.
fn rules_for(house: &House, task: &str) -> Option<String> {
    let graph = house.graph().ok();
    let task = graph.as_ref().and_then(|graph| graph.get_task(task));
    let whose = task.and_then(|task| task.agent.clone());
    let asked_alone = task
        .and_then(HouseholdTask::family_origin)
        .filter(|asked| asked.channel.is_private());
    let helpers = worksgood::chat_sessions::list(&house.wg).unwrap_or_default();
    let this_one = helpers
        .into_iter()
        .filter(|(_, helper)| helper.agent_id.is_some() && helper.agent_id == whose);
    let names: Vec<String> = this_one.flat_map(|(_, helper)| helper.aliases).collect();
    parity::standing_rules(&house.root, |rule| {
        let by_another = asked_alone
            .as_ref()
            .is_some_and(|asked| asked.requester != rule.requester);
        !rule.private || (names.contains(&rule.persona) && !by_another)
    })
}

fn with_patience(
    house: &House,
    claude: &[String],
    prompt: &str,
    task: &str,
    until: Instant,
    pauses: &[u64],
) -> Result<i32> {
    let mut prompt = prompt.to_string();
    let mut resume: Option<String> = None;
    let mut pauses = pauses.iter().copied();
    loop {
        let end = match &resume {
            Some(id) => once(house, claude, &["--resume", id], CONTINUE)?,
            None => once(house, claude, &[], &prompt)?,
        };
        let error = end.error.as_deref().unwrap_or_default();
        if resume.is_some() && error.contains("No conversation found") {
            resume = None;
            prompt = format!("{CONTINUE}\n\n{prompt}");
            continue;
        }
        let Some(trouble) = Trouble::in_error(error) else {
            if end.error.is_none() && end.exit == 0 {
                Reach::update(house, Reach::works)?;
            }
            return Ok(end.exit);
        };
        if end.turns > 1 {
            resume = end.session.or(resume);
        }
        // Waiting here does not sign anybody in.
        let pause = pauses.next().filter(|_| !trouble.needs_owner());
        let pause = pause.map(Duration::from_secs);
        match pause.filter(|p| Instant::now() + *p < until) {
            Some(p) => {
                eprintln!("[casa] could not reach Claude ({error}); again in {p:?}");
                std::thread::sleep(p);
            }
            None => {
                eprintln!("[casa] could not reach Claude ({error}); the keeper will try later");
                let now = Utc::now();
                Reach::update(house, |r| {
                    r.lost(trouble, error, now);
                    r.wait(task, now);
                })?;
                return Ok(TRY_LATER);
            }
        }
    }
}

/// One Claude run. Its output passes through untouched, because WG reads it too.
fn once(house: &House, claude: &[String], extra: &[&str], prompt: &str) -> Result<Ending> {
    let (program, args) = claude
        .split_first()
        .context("no helper program was given")?;
    // WG only says "claude", see `engine::launcher`.
    let program = match program.as_str() {
        "claude" => super::claude::program(),
        another => another.into(),
    };
    let mut child = Command::new(&program)
        .args(args)
        .args(extra)
        .current_dir(&house.root)
        .env("WG_PROJECT_ROOT", &house.root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .with_context(|| format!("could not start {}", program.display()))?;

    // Fed from a thread: a long task and a long answer must not wait for each other.
    let mut stdin = child.stdin.take().context("helper has no input")?;
    let prompt = prompt.to_string();
    let feeder = std::thread::spawn(move || stdin.write_all(prompt.as_bytes()));

    let mut end = Ending::default();
    let mut out = std::io::stdout();
    for line in BufReader::new(child.stdout.take().context("helper has no output")?).split(b'\n') {
        let line = line?;
        out.write_all(&line)?;
        out.write_all(b"\n")?;
        out.flush()?;
        end.read(&line);
    }
    let status = child.wait()?;
    // A helper that stops early closes its input; its own exit says why.
    let _ = feeder.join();
    end.exit = status.code().unwrap_or(1);
    Ok(end)
}

impl Ending {
    fn read(&mut self, line: &[u8]) {
        let Ok(event) = serde_json::from_slice::<Value>(line) else {
            return;
        };
        if let Some(id) = event["session_id"].as_str() {
            self.session = Some(id.to_string());
        }
        if event["type"] == "result" {
            self.turns = event["num_turns"].as_u64().unwrap_or(0);
            let text = [&event["result"], &event["errors"]]
                .into_iter()
                .find(|v| !v.is_null())
                .map(|v| v.as_str().map_or_else(|| v.to_string(), String::from));
            self.error = (event["is_error"] == true).then(|| text.unwrap_or_default());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A house, and a stand-in for Claude that says each line of `script` on successive runs.
    fn house(script: &[&str]) -> (tempfile::TempDir, House, Vec<String>) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir(root.join(".wg")).unwrap();
        for (i, s) in script.iter().enumerate() {
            std::fs::write(root.join(format!("answer{}", i + 1)), s).unwrap();
        }
        let fake = root.join("claude");
        std::fs::write(
            &fake,
            "#!/bin/sh\necho run >> runs; n=$(grep -c run runs); echo \"$@\" > args$n; cat > prompt$n\n\
             cat answer$n; grep -q '\"is_error\":true' answer$n && exit 1; exit 0\n",
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let house = House::new(&root.join(".wg")).unwrap();
        (
            dir,
            house,
            vec![fake.display().to_string(), "--print".into()],
        )
    }

    fn said(error: bool, turns: u32, text: &str) -> String {
        format!(
            "{{\"type\":\"system\",\"session_id\":\"s-1\"}}\n{{\"type\":\"result\",\"is_error\":\
             {error},\"num_turns\":{turns},\"result\":\"{text}\",\"session_id\":\"s-1\"}}\n"
        )
    }

    fn go(house: &House, claude: &[String]) -> i32 {
        let until = Instant::now() + Duration::from_secs(60);
        with_patience(house, claude, "do the job", "t1", until, &[0, 0]).unwrap()
    }

    fn file(house: &House, name: &str) -> String {
        std::fs::read_to_string(house.root.join(name)).unwrap_or_default()
    }

    #[test]
    fn a_drop_half_way_continues_the_same_conversation() {
        let dropped = said(true, 80, "API Error: Connection closed mid-response.");
        let (_d, house, claude) = house(&[&dropped, &said(false, 3, "done")]);
        assert_eq!(go(&house, &claude), 0);
        assert_eq!(file(&house, "prompt1"), "do the job");
        assert!(file(&house, "args2").contains("--resume s-1"));
        assert!(file(&house, "prompt2").contains("same message twice"));
        assert_eq!(Reach::read(&house).unwrap().trouble, None);
    }

    #[test]
    fn a_run_that_never_got_going_starts_with_the_task_again() {
        let no_network = said(true, 1, "API Error: Unable to connect to API (ENOTFOUND)");
        let (_d, house, claude) = house(&[&no_network, &said(false, 3, "done")]);
        assert_eq!(go(&house, &claude), 0);
        assert!(!file(&house, "args2").contains("--resume"));
        assert_eq!(file(&house, "prompt2"), "do the job");
    }

    #[test]
    fn a_lost_sign_in_is_handed_over_at_once_and_the_task_is_remembered() {
        let (_d, house, claude) = house(&[&said(true, 1, "Login expired · Run /login")]);
        assert_eq!(go(&house, &claude), TRY_LATER);
        assert_eq!(
            file(&house, "runs").lines().count(),
            1,
            "no point in trying again"
        );
        let reach = Reach::read(&house).unwrap();
        assert_eq!(reach.trouble, Some(Trouble::SignIn));
        assert!(reach.waiting.contains_key("t1"));
    }

    #[test]
    fn a_long_outage_is_handed_over_after_a_few_attempts() {
        let down = said(true, 1, "API Error: Repeated 529 Overloaded errors.");
        let (_d, house, claude) = house(&[&down, &down, &down, &down]);
        assert_eq!(go(&house, &claude), TRY_LATER);
        assert_eq!(file(&house, "runs").lines().count(), 3);
        assert_eq!(
            Reach::read(&house).unwrap().trouble,
            Some(Trouble::Connection)
        );
    }

    #[test]
    fn a_failure_of_the_work_is_reported_as_one_and_not_retried() {
        let (_d, house, claude) = house(&[&said(true, 9, "API Error: 400 prompt is too long")]);
        assert_eq!(go(&house, &claude), 1);
        assert_eq!(file(&house, "runs").lines().count(), 1);
        assert_eq!(Reach::read(&house).unwrap().trouble, None);
    }

    #[test]
    fn a_conversation_that_cannot_be_resumed_starts_over() {
        let dropped = said(true, 12, "API Error: Connection dropped (ECONNRESET)");
        let gone = said(true, 0, "No conversation found with session ID: s-1");
        let (_d, house, claude) = house(&[&dropped, &gone, &said(false, 2, "done")]);
        assert_eq!(go(&house, &claude), 0);
        let prompt = file(&house, "prompt3");
        assert!(prompt.contains("same message twice") && prompt.ends_with("do the job"));
    }

    #[test]
    fn the_helper_works_in_the_house_folder() {
        let (_d, house, claude) = house(&[&said(false, 1, "done")]);
        assert_eq!(go(&house, &claude), 0);
        assert!(house.root.join("runs").exists());
    }
}
