//! What "we could not reach Claude" looks like, and which jobs are waiting for it to pass.
//!
//! The messages in the tests come from one house's own history: of 8,791 helper runs, 154 ended in
//! an error, and about 148 of those were a lost sign-in, a spending limit or a dropped connection.
//! Each had been recorded as the task failing, and a recurring job that "failed" never ran again.

use std::collections::BTreeMap;

use anyhow::Result;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use super::{House, read_state, update_state};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Trouble {
    /// Somebody has to sign in again.
    SignIn,
    /// The account reached a spending or usage limit.
    Limit,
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
        } else if says(&[
            "usage limit",
            "spend limit",
            "hit your limit",
            "credit balance",
        ]) {
            Some(Self::Limit)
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

/// What the house knows about reaching Claude. Helpers write it, the keeper acts on it.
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

    /// A helper got through. Whatever is waiting can go again; the keeper sees to that.
    pub fn works(&mut self) {
        self.trouble = None;
        self.since = None;
        self.next_try = None;
        self.tries = 0;
    }

    /// A helper could not get through, and `task` is still to be done.
    pub fn lost(&mut self, trouble: Trouble, detail: &str, task: &str, now: DateTime<Utc>) {
        if self.trouble != Some(trouble) {
            self.since = Some(now);
            self.tries = 0;
            self.next_try = Some(now + Duration::minutes(WAIT[0]));
        }
        self.trouble = Some(trouble);
        self.detail = detail.chars().take(300).collect();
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

    /// The message the owner should get now, if any: once when it starts and once a day while it
    /// lasts. A dropped connection usually passes, so that one waits two hours first.
    pub fn news(&self, now: DateTime<Utc>) -> Option<String> {
        let Some(trouble) = self.trouble else {
            return self.told_owner.map(|_| {
                "Claude is working again. I'm catching up on what was waiting.".to_string()
            });
        };
        let since = self.since.unwrap_or(now);
        if self
            .told_owner
            .is_some_and(|t| now - t < Duration::hours(24))
            || (!trouble.needs_owner() && now - since < Duration::hours(2))
        {
            return None;
        }
        let what = match trouble {
            Trouble::SignIn => {
                "The house can't sign in to Claude, so the helpers have stopped. On the house \
                 computer, open a terminal, run `claude` and sign in. I'll carry on by myself as \
                 soon as it works."
            }
            Trouble::Limit => {
                "Your Claude account has reached its limit, so the helpers have stopped. I'll \
                 keep checking and carry on by myself when it opens up."
            }
            Trouble::Connection => {
                "The house hasn't been able to reach Claude for a while. If your internet is down, \
                 there is nothing to do: I'll keep trying and carry on by myself."
            }
        };
        Some(format!("{what}\n\nClaude said: {}", self.detail))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(min: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_797_000_000, 0).unwrap() + Duration::minutes(min)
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
        r.lost(Trouble::SignIn, "Login expired", "weekly-plan", at(0));
        r.lost(Trouble::SignIn, "Login expired", "review", at(1));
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
        let mut r = Reach::default();
        assert_eq!(r.news(at(0)), None);
        r.lost(Trouble::SignIn, "Login expired", "t", at(0));
        assert!(r.news(at(0)).unwrap().contains("sign in"));
        r.told_owner = Some(at(0));
        assert_eq!(r.news(at(60 * 23)), None);
        assert!(r.news(at(60 * 24)).is_some());
        r.works();
        assert!(r.news(at(60 * 25)).unwrap().contains("working again"));
        r.told_owner = None;
        assert_eq!(r.news(at(60 * 26)), None);
    }

    #[test]
    fn a_short_drop_in_the_connection_is_nobodys_problem() {
        let mut r = Reach::default();
        r.lost(Trouble::Connection, "ENOTFOUND", "t", at(0));
        assert_eq!(r.news(at(119)), None);
        assert!(r.news(at(120)).is_some());
        r.lost(Trouble::Connection, "ENOTFOUND", "t", at(130));
        assert_eq!(r.since, Some(at(0)), "it is still the same outage");
    }
}
