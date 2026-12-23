//! Asking Claude, or whichever model answers for it (see [`super::brain`]): what "we could not reach
//! it" looks like, and which jobs are waiting for that to pass.
//!
//! The messages in the tests come from one house's own history: of 8,791 helper runs, 154 ended in
//! an error, and about 148 of those were a lost sign-in, a spending limit or a dropped connection.
//! Each had been recorded as the task failing, and a recurring job that "failed" never ran again.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::brain::Brain;
use super::{House, read_state, tell_within, update_state};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Trouble {
    /// Somebody has to sign in again.
    SignIn,
    /// The account reached a spending or usage limit.
    Limit,
    /// The model that was chosen is gone, or no helper can work with it.
    Model,
    /// The network or the service. Passes by itself.
    Connection,
}

impl Trouble {
    /// Read the error a Claude run ended with. `None` means the run failed for a reason of its own.
    pub fn in_error(message: &str) -> Option<Self> {
        let m = message.trim().to_lowercase();
        let says = |words: &[&str]| words.iter().any(|w| m.contains(w));
        if says(&[
            "login expired",
            "not logged in",
            "run /login",
            "re-authenticate",
            "invalid api key",
            "authentication_error",
            "api error: 401",
        ]) {
            Some(Self::SignIn)
        } else if says(&["not your usage limit"]) {
            Some(Self::Connection)
        } else if says(&[
            "usage limit",
            "spend limit",
            "credit balance",
            "out of usage",
            "out of extra usage",
            "usage credits",
            "key limit exceeded",
            "api error: 402",
        ]) || (says(&["hit your ", "reached your "]) && says(&["limit"]))
        {
            Some(Self::Limit)
        } else if says(&["issue with the selected model", "does not support tools"]) {
            Some(Self::Model)
        } else if m.starts_with("api error") {
            // These reject the request itself; asking again would be refused again.
            let refused = ["400", "403", "404", "413", "422"];
            let is_refusal = refused
                .iter()
                .any(|c| m.starts_with(&format!("api error: {c}")));
            (!is_refusal).then_some(Self::Connection)
        } else {
            None
        }
    }

    /// Only a person can fix these.
    pub fn needs_owner(self) -> bool {
        self != Self::Connection
    }
}

/// Claude said this instead of doing what it was asked.
#[derive(Debug)]
pub struct Refused {
    pub trouble: Option<Trouble>,
    pub said: String,
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "Claude refused: {}", self.said)
    }
}

impl std::error::Error for Refused {}

/// The Claude program does not know an option that was to keep it to what it may do, and said this. It
/// is not asked again without. `--tools` came with 2.0.31, `--restricted` with 2.1.248.
#[derive(Debug)]
pub struct TooOld(String);

impl fmt::Display for TooOld {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(
            f,
            "The Claude program on this computer is too old. Update it (`claude update`), then try \
             again. It said: {}",
            self.0
        )
    }
}

impl std::error::Error for TooOld {}

/// What Claude may do to find an answer. Words from outside can be in what it is asked (something
/// forwarded, a photo, a calendar entry), and they must not be able to make it do more.
#[derive(Debug, Clone, Copy)]
pub enum May<'a> {
    OnlyAnswer,
    /// Look at the files in this folder, and at no others.
    LookInto(&'a Path),
    /// Whatever a helper may.
    DoEverything,
}

/// The Claude program: the one that this house was given or, without one, the first on the PATH.
pub fn program() -> PathBuf {
    let given = std::env::var_os("CASA_CLAUDE_BIN").map(PathBuf::from);
    given
        .filter(|program| program.is_file())
        .unwrap_or_else(|| "claude".into())
}

/// Ask for one answer and wait for it. A failure that Claude itself reports is a [`Refused`].
pub fn ask(model: &str, prompt: &str, may: May, limit: std::time::Duration) -> Result<String> {
    ask_this(&program(), model, prompt, may, limit)
}

fn ask_this(
    program: &Path,
    model: &str,
    prompt: &str,
    may: May,
    limit: std::time::Duration,
) -> Result<String> {
    let mut claude = Command::new(program);
    // It would go on for minutes, and somebody is waiting to hear what is wrong.
    claude.env("CLAUDE_CODE_MAX_RETRIES", "2");
    claude.args(["--print", "--output-format", "json", "--model", model]);
    match may {
        // Without the last one it opens every file that the words name with an @, by itself.
        May::OnlyAnswer => claude
            .args(["--tools", "", "--strict-mcp-config"])
            .env("CLAUDE_CODE_DISABLE_ATTACHMENTS", "1"),
        May::LookInto(folder) => claude
            .args(["--tools", "Read", "--strict-mcp-config", "--restricted"])
            .current_dir(folder),
        May::DoEverything => claude.args(["--tools", "default"]),
    };
    // Without this one it takes the mode that somebody chose for their own work on this computer, and
    // with the automatic one it also reads the rules they wrote for that. A helper takes those for its
    // own: it "can't write to the family's group", or something "needs the owner's yes".
    let mode = match may {
        May::DoEverything => "bypassPermissions",
        _ => "default",
    };
    claude.args(["--permission-mode", mode]);
    let (_, said, errors) = tell_within(&mut claude, prompt, limit).context("Claude")?;
    let errors = errors.trim();
    let answer: Value = match serde_json::from_str(said.trim()) {
        Ok(answer) => answer,
        Err(_) if errors.contains("unknown option") => {
            return Err(TooOld(errors.to_string()).into());
        }
        Err(error) => {
            return Err(error).with_context(|| format!("Claude gave no answer: {errors}"));
        }
    };
    let said = answer["result"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_string();
    if answer["is_error"] == true {
        let trouble = Trouble::in_error(&said);
        return Err(Refused { trouble, said }.into());
    }
    ensure!(!said.is_empty(), "Claude gave an empty answer");
    Ok(said)
}

/// [`ask`] for somebody in a chat. If it fails for a reason that only the owner can do something
/// about, the keeper will tell them; [`sorry`] is for whoever is waiting.
pub fn answer(
    wg: &Path,
    prompt: &str,
    may: May,
    model: &str,
    limit: std::time::Duration,
) -> Result<String> {
    // Without the model that the family chose, nobody else is asked in its place.
    super::brain(wg)?;
    let answer = ask(model, prompt, may, limit);
    let house = House::new(wg)?;
    let noted = match &answer {
        Ok(_) => Reach::read(&house).and_then(|reach| match reach.trouble {
            Some(_) => Reach::update(&house, Reach::works),
            None => Ok(()),
        }),
        Err(error) => match error.downcast_ref() {
            Some(Refused {
                trouble: Some(trouble),
                said,
            }) if trouble.needs_owner() => {
                Reach::update(&house, |r| r.lost(*trouble, said, Utc::now()))
            }
            _ => Ok(()),
        },
    };
    if let Err(error) = noted {
        eprintln!("[casa] could not note how Claude is doing: {error:#}");
    }
    answer
}

/// Why there is no answer, for whoever is waiting for one, if it is anything that people can
/// understand.
pub fn sorry(wg: &Path, error: &anyhow::Error) -> Option<String> {
    let brain = match super::brain(wg) {
        Ok(brain) => brain,
        Err(unusable) => return Some(format!("Sorry, I can't answer right now: {unusable}.")),
    };
    if error.is::<TooOld>() {
        let what = "The Claude program on the house computer is too old for it.";
        let next = "Whoever looks after the house can update it.";
        return Some(format!("Sorry, I can't answer that. {what} {next}"));
    }
    let trouble = error.downcast_ref::<Refused>()?.trouble?;
    let next = match trouble {
        Trouble::Connection => "Please try me again in a few minutes.",
        Trouble::Limit => "Please try me again later.",
        Trouble::SignIn | Trouble::Model => {
            "Whoever looks after the house can put that right on the Settings page, under Brains."
        }
    };
    let what = trouble.in_short(&brain);
    Some(format!("Sorry, I can't answer right now. {what}. {next}"))
}

/// What the house knows about reaching Claude. Whoever asks it writes that down, and the keeper acts
/// on it.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Reach {
    pub trouble: Option<Trouble>,
    pub since: Option<DateTime<Utc>>,
    /// What Claude last answered, for the owner.
    #[serde(default)]
    pub detail: String,
    /// Tasks that stopped only because of this, and when.
    #[serde(default)]
    pub waiting: BTreeMap<String, DateTime<Utc>>,
    pub next_try: Option<DateTime<Utc>>,
    #[serde(default)]
    pub tries: u32,
    pub told_owner: Option<DateTime<Utc>>,
}

const FILE: &str = "reach-claude.json";

/// Minutes before each new attempt while the trouble lasts.
const WAIT: [i64; 5] = [2, 5, 10, 20, 30];

impl Reach {
    pub fn read(house: &House) -> Result<Self> {
        read_state(&house.state(FILE))
    }

    pub fn update<R>(house: &House, change: impl FnOnce(&mut Self) -> R) -> Result<R> {
        update_state(&house.state(FILE), change)
    }

    /// Somebody got through. Whatever is waiting can go again; the keeper sees to that.
    pub fn works(&mut self) {
        self.trouble = None;
        self.since = None;
        self.next_try = None;
        self.tries = 0;
    }

    /// Somebody could not get through.
    pub fn lost(&mut self, trouble: Trouble, detail: &str, now: DateTime<Utc>) {
        if self.trouble != Some(trouble) {
            self.since = Some(now);
            self.tries = 0;
            self.next_try = Some(now + Duration::minutes(WAIT[0]));
        }
        self.trouble = Some(trouble);
        self.detail = detail.chars().take(300).collect();
    }

    /// `task` is still to be done.
    pub fn wait(&mut self, task: &str, now: DateTime<Utc>) {
        self.waiting.entry(task.to_string()).or_insert(now);
    }

    /// Which waiting tasks to start again now. While the trouble lasts that is one at a time, at
    /// growing intervals: the attempt itself is the test. Once something got through, all of them.
    pub fn due(&mut self, now: DateTime<Utc>) -> Vec<String> {
        if self.trouble.is_none() {
            return std::mem::take(&mut self.waiting).into_keys().collect();
        }
        if self.waiting.is_empty() || self.next_try.is_some_and(|t| now < t) {
            return vec![];
        }
        self.tries += 1;
        let wait = WAIT[(self.tries as usize).min(WAIT.len() - 1)];
        self.next_try = Some(now + Duration::minutes(wait));
        let first = self.waiting.iter().min_by_key(|(_, at)| **at);
        first.map(|(task, _)| task.clone()).into_iter().collect()
    }

    /// The message the owner should get now, if any: once when it starts and once a day while work is
    /// waiting. A dropped connection usually passes, so that one waits two hours first.
    pub fn news(&self, brain: &Brain, now: DateTime<Utc>) -> Option<String> {
        let name = brain.name;
        let Some(trouble) = self.trouble else {
            return self
                .told_owner
                .map(|_| format!("{name} is working again. I'm catching up on what was waiting."));
        };
        let since = self.since.unwrap_or(now);
        // With nothing to start again, nobody has tried since.
        let only_once = self.waiting.is_empty();
        if self
            .told_owner
            .is_some_and(|t| only_once || now - t < Duration::hours(24))
            || (!trouble.needs_owner() && now - since < Duration::hours(2))
        {
            return None;
        }
        let what = match (trouble, name) {
            (Trouble::SignIn, "Claude") => {
                "The house can't sign in to Claude, so the helpers have stopped. On the house \
                 computer, open a terminal, run `claude` and sign in. Or put a new token in on the \
                 Settings page, under Brains."
                    .into()
            }
            (Trouble::SignIn, _) => format!(
                "{name} doesn't accept the house's key any more, so the helpers have stopped. Put \
                 a new one in on the Settings page, under Brains."
            ),
            (Trouble::Limit, "Claude") => {
                "Your Claude account has reached its limit, so the helpers have stopped.".into()
            }
            (Trouble::Limit, _) => format!(
                "Your account at {name} has no credit left or has reached its limit, so the \
                 helpers have stopped."
            ),
            (Trouble::Model, _) => format!(
                "The helpers can't use the model {} any more, so they have stopped. Choose another \
                 one on the Settings page, under Brains.",
                brain.model
            ),
            (Trouble::Connection, _) => match brain.at_home() {
                Some(place) => format!(
                    "The house hasn't been able to reach {name} at {place} for a while. Is that \
                     computer on, and is {name} running there?"
                ),
                None => format!(
                    "The house hasn't been able to reach {name} for a while. If your internet is \
                     down, there is nothing to do."
                ),
            },
        };
        Some(format!(
            "{what} I'll keep trying and carry on by myself as soon as it works.\n\nIt said: {}",
            self.detail
        ))
    }
}

impl Trouble {
    /// The same in a few words.
    pub fn in_short(self, brain: &Brain) -> String {
        let name = brain.name;
        match self {
            Self::SignIn if name == "Claude" => "The house is not signed in to Claude".into(),
            Self::SignIn => format!("The key that the house has is not the right one for {name}"),
            Self::Limit => format!("The account at {name} has reached its limit"),
            Self::Model => format!("The helpers can't use the model {}", brain.model),
            Self::Connection => match brain.at_home() {
                Some(place) => format!("{name} can't be reached at {place}"),
                None => format!("{name} can't be reached"),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn brain(model: &str) -> Brain {
        let own = format!("[models.default]\nmodel = \"{model}\"\n");
        Brain::of(&toml::from_str(&own).unwrap(), std::path::Path::new(".")).unwrap()
    }

    /// Ask a program that stands in for Claude and ends with `answers`. Also returns how it was
    /// started, each time.
    fn asked(may: May, answers: &str) -> (Result<String>, String) {
        use std::os::unix::fs::PermissionsExt;
        let folder = tempfile::tempdir().unwrap();
        let program = folder.path().join("claude");
        let keep = "printf '[%s]' \"$@\"; echo \" in $(pwd -P), $CLAUDE_CODE_DISABLE_ATTACHMENTS\"";
        let script =
            format!("#!/bin/sh\n{{ {keep}; }} >> \"$0.how\"\ncat > /dev/null\n{answers}\n");
        std::fs::write(&program, script).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let limit = std::time::Duration::from_secs(60);
        let answer = ask_this(&program, "opus", "What's for dinner?", may, limit);
        let how = std::fs::read_to_string(folder.path().join("claude.how")).unwrap();
        (answer, how)
    }

    fn at(min: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_797_000_000, 0).unwrap() + Duration::minutes(min)
    }

    #[test]
    fn whoever_asks_says_what_claude_may_do() {
        let photos = tempfile::tempdir().unwrap();
        let photos = photos.path().canonicalize().unwrap();
        let here = std::env::current_dir().unwrap().canonicalize().unwrap();
        for (may, options, folder, words_only) in [
            (
                May::OnlyAnswer,
                "[--tools][][--strict-mcp-config][--permission-mode][default]",
                &here,
                "1",
            ),
            (
                May::LookInto(&photos),
                "[--tools][Read][--strict-mcp-config][--restricted][--permission-mode][default]",
                &photos,
                "",
            ),
            (
                May::DoEverything,
                "[--tools][default][--permission-mode][bypassPermissions]",
                &here,
                "",
            ),
        ] {
            let (answer, how) = asked(may, r#"echo '{"result": "Pasta."}'"#);
            assert_eq!(answer.unwrap(), "Pasta.");
            let usual = "[--print][--output-format][json][--model][opus]";
            let folder = folder.display();
            assert_eq!(how, format!("{usual}{options} in {folder}, {words_only}\n"));
        }
    }

    #[test]
    fn a_claude_program_that_is_too_old_is_not_asked_again_with_everything_allowed() {
        // What Claude Code 2.0.30 says, and then it stops.
        let says = r#"echo "error: unknown option '--tools'" >&2; exit 1"#;
        let (answer, how) = asked(May::OnlyAnswer, says);
        assert_eq!(how.lines().count(), 1, "{how}");
        let error = answer.unwrap_err();
        assert!(error.to_string().contains("too old"), "{error}");

        let house = tempfile::tempdir().unwrap();
        let heard = sorry(house.path(), &error.context("a photo")).unwrap();
        assert!(heard.contains("house can update it"), "{heard}");

        let (answer, _) = asked(May::OnlyAnswer, "echo 'out of memory' >&2; exit 1");
        assert_eq!(sorry(house.path(), &answer.unwrap_err()), None);
    }

    #[test]
    fn recognises_every_way_this_house_really_lost_claude() {
        use Trouble::*;
        for (want, said) in [
            (
                Limit,
                "API Error: 400 You have reached your specified API usage limits. You will regain access on 2026-09-01 at 00:00 UTC.",
            ),
            (
                Limit,
                "You've hit your monthly spend limit · raise it at claude.ai/settings/usage",
            ),
            (Limit, "You've hit your session limit · resets 2pm"),
            (
                Limit,
                "You've reached your Fable limit for this week. Switch models?",
            ),
            (
                Limit,
                "You're out of usage credits. /model to switch models.",
            ),
            (
                Connection,
                "API Error: Server is temporarily limiting requests (not your usage limit)",
            ),
            (
                SignIn,
                "Login expired · Run /login to sign in again, or re-authenticate your Anthropic profile",
            ),
            (SignIn, "Not logged in · Please run /login"),
            (
                Connection,
                "API Error: Connection closed mid-response. The response above may be incomplete.",
            ),
            (
                Connection,
                "API Error: Unable to connect to API (ConnectionRefused)",
            ),
            (
                Connection,
                "API Error: Can't reach the API server — check your internet or DNS (ENOTFOUND)",
            ),
            (
                Connection,
                "API Error: Repeated 529 Overloaded errors. The API is at capacity",
            ),
            (
                Connection,
                "API Error: 529 Overloaded. This is a server-side issue",
            ),
            (
                Connection,
                "API Error: Unable to connect to API: SSL certificate hostname mismatch",
            ),
            (Connection, "API Error: Connection dropped (ECONNRESET)"),
            (
                Connection,
                "API Error: ENOENT: no such file or directory, stat '/home/x/credentials.lock'",
            ),
            (
                Connection,
                "API Error: User OAuth refresh failed to reach token endpoint: TimeoutError",
            ),
            (
                Connection,
                "API Error: No response from API (waited 3m, then 10m on the retry).",
            ),
        ] {
            assert_eq!(Trouble::in_error(said), Some(want), "{said}");
        }
    }

    #[test]
    fn recognises_how_other_models_refuse() {
        use Trouble::*;
        for (want, said) in [
            (
                SignIn,
                "Failed to authenticate. API Error: 401 User not found.",
            ),
            (
                Limit,
                "API Error: 402 This request requires more credits, or fewer max_tokens.",
            ),
            (
                Limit,
                "API Error: 403 Key limit exceeded (total limit). Manage it using https://openrouter.ai/settings/keys",
            ),
            (
                Model,
                "There's an issue with the selected model (qwen3.5). It may not exist or you may not have access to it. Run --model to pick a different model.",
            ),
            (
                Model,
                "API Error: 400 registry.ollama.ai/library/gemma:2b does not support tools",
            ),
            (
                Connection,
                "API Error: Request rejected (429) · Rate limit exceeded: free-models-per-day",
            ),
            (
                Connection,
                "API Error: 500 llama runner process has terminated. This is a server-side issue",
            ),
            (
                Connection,
                "API Error: Connection refused — a firewall or proxy may be blocking it (ECONNREFUSED)",
            ),
        ] {
            assert_eq!(Trouble::in_error(said), Some(want), "{said}");
        }
    }

    #[test]
    fn the_owner_is_told_what_to_do_about_the_model_they_have() {
        let news = |trouble, model: &str| {
            let mut r = Reach::default();
            r.lost(trouble, "no", at(0));
            r.news(&brain(model), at(120)).unwrap()
        };
        let at_home = news(Trouble::Connection, "claude:ollama:qwen3.5");
        assert!(
            at_home.contains("Ollama at http://127.0.0.1:11434"),
            "{at_home}"
        );
        assert!(news(Trouble::Connection, "claude:opus").contains("your internet is down"));
        let gone = news(Trouble::Model, "claude:ollama:qwen3.5");
        assert!(
            gone.contains("the model qwen3.5") && gone.contains("Settings"),
            "{gone}"
        );
        assert!(news(Trouble::SignIn, "claude:opus").contains("run `claude`"));
        assert!(!news(Trouble::SignIn, "claude:ollama:qwen3.5").contains("Claude"));
    }

    #[test]
    fn whoever_waits_in_a_chat_hears_why_there_is_no_answer() {
        let house = tempfile::tempdir().unwrap();
        let hears = |model: &str, said: &str| {
            let settings = format!("[models.default]\nmodel = \"{model}\"\n");
            std::fs::write(house.path().join("config.toml"), settings).unwrap();
            let (trouble, said) = (Trouble::in_error(said), said.into());
            sorry(house.path(), &Refused { trouble, said }.into()).unwrap_or_default()
        };
        for (model, said, want) in [
            (
                "claude:opus",
                "Not logged in · Please run /login",
                "The house is not signed in to Claude. Whoever looks after the house",
            ),
            (
                "claude:opus",
                "You've hit your session limit · resets 2pm",
                "Please try me again later.",
            ),
            (
                "claude:ollama:qwen3.5",
                "API Error: Connection refused (ECONNREFUSED)",
                "Ollama can't be reached at http://127.0.0.1:11434. Please try me again in a few",
            ),
            (
                "codex:gpt-5",
                "",
                "the helpers are set to run on codex:gpt-5, and Casa can't do that",
            ),
        ] {
            let heard = hears(model, said);
            assert!(
                heard.starts_with("Sorry, I can't answer right now"),
                "{heard}"
            );
            assert!(heard.contains(want), "{heard}");
        }
        assert_eq!(
            hears("claude:opus", "API Error: 400 prompt is too long"),
            ""
        );
    }

    #[test]
    fn a_failure_of_the_work_itself_is_not_an_outage() {
        for said in [
            "['[ede_diagnostic] result_type=user last_content_type=n/a stop_reason=tool_use']",
            "API Error: 400 prompt is too long: 210000 tokens > 200000 maximum",
            "API Error: 404 model not found",
            "I could not find next week's plan",
            "",
        ] {
            assert_eq!(Trouble::in_error(said), None, "{said}");
        }
    }

    #[test]
    fn while_it_lasts_one_task_is_tried_at_growing_intervals_then_all_go() {
        let mut r = Reach::default();
        r.lost(Trouble::SignIn, "Login expired", at(0));
        r.wait("weekly-plan", at(0));
        r.wait("review", at(1));
        assert!(r.due(at(1)).is_empty(), "not straight away");
        assert_eq!(r.due(at(2)), ["weekly-plan"], "the one that waited longest");
        assert!(r.due(at(6)).is_empty());
        assert_eq!(r.due(at(7)), ["weekly-plan"]);
        assert!(r.due(at(16)).is_empty());

        r.works();
        assert_eq!(r.due(at(10)), ["review", "weekly-plan"], "both, at once");
        assert!(r.due(at(11)).is_empty(), "and only once");
    }

    #[test]
    fn the_owner_hears_once_then_daily_then_when_it_is_over() {
        let (mut r, claude) = (Reach::default(), brain("claude:opus"));
        assert_eq!(r.news(&claude, at(0)), None);
        r.lost(Trouble::SignIn, "Login expired", at(0));
        assert!(r.news(&claude, at(0)).unwrap().contains("sign in"));
        r.told_owner = Some(at(0));
        assert_eq!(r.news(&claude, at(60 * 24)), None, "only a chat, long ago");
        r.wait("t", at(0));
        assert_eq!(r.news(&claude, at(60 * 23)), None);
        assert!(r.news(&claude, at(60 * 24)).is_some());
        r.works();
        assert!(
            r.news(&claude, at(60 * 25))
                .unwrap()
                .contains("working again")
        );
        r.told_owner = None;
        assert_eq!(r.news(&claude, at(60 * 26)), None);
    }

    #[test]
    fn a_short_drop_in_the_connection_is_nobodys_problem() {
        let (mut r, claude) = (Reach::default(), brain("claude:opus"));
        r.lost(Trouble::Connection, "ENOTFOUND", at(0));
        assert_eq!(r.news(&claude, at(119)), None);
        assert!(r.news(&claude, at(120)).is_some());
        r.lost(Trouble::Connection, "ENOTFOUND", at(130));
        assert_eq!(r.since, Some(at(0)), "it is still the same outage");
    }
}
