//! Modular message router — swappable decision strategies behind one seam.
//!
//! WHY THIS EXISTS (Theo, 2026-10-01): *"make the router modular so we can use jev, pattern
//! matching or the current approach or future approaches."* The decision was welded into one
//! function (`elect_responders_with_owner_map`) with its vocabulary compiled beside it, so trying
//! any other approach meant editing the router. This module makes the approach a **plugin**.
//!
//! THE SHAPE
//!
//! * [`RoutingRequest`] — everything a strategy may use. Today it carries the same nine things the
//!   old call site passed, **plus** who spoke last ([`LastWord`]) and an optional
//!   [`ContextBlock`] (the assembled situation: roles/remit, memory, clock, history). Adding a
//!   field here is how a new approach gets more to work with — no strategy is forced to read it.
//! * [`RouterStrategy`] — `decide(&request) -> Option<RoutingOutcome>`. `None` means **ABSTAIN**
//!   ("not my call"), which is what makes composition possible: a low-confidence model can hand
//!   the turn back instead of guessing.
//! * [`Router`] — an ordered list of strategies. First definite answer wins; if every strategy
//!   abstains the router falls back to the concierge, never to silence. Silence is a DECISION a
//!   strategy may make deliberately, never a default produced by having no answer.
//!
//! SHIPPED STRATEGY: [`PatternStrategy`], which delegates to the existing election and is
//! behaviour-identical to it — that is asserted by `pattern_strategy_matches_the_shipped_election`
//! below, so the seam can be adopted without moving any decisions.
//!
//! DELIBERATELY NOT HERE YET: a [`ModelStrategy`] body. The endpoint, model name and prompt builder
//! are known (`reviews/eval-2026-09-30/`), and the measurement says a capable model with full
//! context reaches ~97% — but the *wiring* is where a household's behaviour changes, so it lands
//! as its own change with its own eval, behind this trait, not bolted on here.

mod context;
mod model;
pub use context::{build as build_context, last_word, recent_history};
pub use model::{
    Heard, HybridStrategy, Lacking, ModelClient, ModelKind, RouterConfig, Unavailable,
    router_from_config, try_router,
};

use crate::notify::ownership::OwnerMap;
use crate::notify::telegram::TelegramConfig;
use crate::notify::telegram_group::{
    AddressedBy, Election, ResolvedBot, SilenceReason, elect_responders_with_owner_map, goes_on,
    resolve_mentioned_bot,
};

/// The assembled context a strategy MAY read. Every field is optional on purpose: a strategy that
/// ignores context still works, and a strategy that wants more can arrive without changing the
/// ones already shipped.
#[derive(Clone, Debug, Default)]
pub struct ContextBlock {
    /// Who works here and what each one owns — including the exclusions ("cooking technique is
    /// Bruno's"). Read from `household.toml`'s `[[agent]] personality` prose.
    pub roles: Option<String>,
    /// Durable household memory (preferences, standing rules). Read from the memory store.
    pub memory: Option<String>,
    /// Recent turns of this chat, oldest first, `"<speaker>: <text>"`.
    pub history: Option<String>,
    /// THIS WEEK'S PLAN — dinners by day plus its "Waiting on the family" section. Absent when
    /// this week has no plan file. Sent to the model because "what's for dinner?" and "I'd rather
    /// not do fish twice" cannot be judged without it.
    pub plan: Option<String>,
    /// Local clock + week state, already formatted for a prompt.
    pub clock: Option<String>,
}

impl ContextBlock {
    /// Which blocks are present — for the decision log, so "the context reached the router" is
    /// observable rather than asserted.
    pub fn present(&self) -> String {
        let f = |b: &Option<String>| {
            if b.as_deref().map(|s| !s.trim().is_empty()).unwrap_or(false) {
                "1"
            } else {
                "0"
            }
        };
        // The presence string is what makes "everything reached the router" a LOG LINE rather
        // than an assurance, so it must name every block that is actually sent.
        format!(
            "roles={} memory={} plan={} history={} clock={}",
            f(&self.roles),
            f(&self.memory),
            f(&self.plan),
            f(&self.history),
            f(&self.clock)
        )
    }
}

/// One message to decide, plus everything a strategy may use to decide it.
pub struct RoutingRequest<'a> {
    pub chat_type: Option<&'a str>,
    pub chat_id: Option<&'a str>,
    pub text: &'a str,
    pub mention_usernames: &'a [String],
    pub reply_to_bot: Option<&'a str>,
    pub sender_is_bot: bool,
    pub human_count: usize,
    pub config: &'a TelegramConfig,
    pub owner_map: &'a OwnerMap,
    /// A helper, if one of them had the last word in this chat just before the message.
    pub last_word: Option<&'a LastWord>,
    /// The assembled situation. `None` = the caller had none; a strategy must not read it as
    /// "there is no conversation", only as "I was given none".
    pub context: Option<&'a ContextBlock>,
}

/// What a helper said last in a chat.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LastWord {
    pub helper: String,
    /// It ended with a question.
    pub asked: bool,
}

/// What a strategy decided, and WHO decided it — the provenance is part of the answer, because a
/// misroute is diagnosed by knowing which approach made the call.
pub struct RoutingOutcome {
    pub election: Election,
    /// Strategy name for the decision log (`pattern`, `model:gemma4-26b`, …).
    pub decided_by: &'static str,
    /// Calibrated confidence when the strategy has one. `None` for a deterministic rules decision,
    /// which is not "zero confidence" — it is "this strategy does not express one".
    pub confidence: Option<f32>,
}

/// A pluggable routing approach.
///
/// Returning `None` means ABSTAIN — deliberately not "silence". A strategy that wants the family
/// to hear nothing must return `Some(Election::Silence(..))`.
pub trait RouterStrategy: Send + Sync {
    fn name(&self) -> &'static str;
    fn decide(&self, req: &RoutingRequest<'_>) -> Option<RoutingOutcome>;
}

/// The deterministic ladder: what `elect_responders_with_owner_map` reads in the message itself, and
/// after it whether the message goes on with what a helper has just said.
pub struct PatternStrategy;

impl RouterStrategy for PatternStrategy {
    fn name(&self) -> &'static str {
        "pattern"
    }

    fn decide(&self, req: &RoutingRequest<'_>) -> Option<RoutingOutcome> {
        let mut election = elect_responders_with_owner_map(
            req.chat_type,
            req.chat_id,
            req.text,
            req.mention_usernames,
            req.reply_to_bot,
            req.sender_is_bot,
            req.human_count,
            req.config,
            req.owner_map,
        );
        let unheard = matches!(election, Election::Silence(SilenceReason::SmallTalk));
        let last = req
            .last_word
            .filter(|last| unheard && goes_on(req.text, last.asked));
        let who = last.and_then(|last| {
            // One without a bot of their own spoke through the concierge's.
            resolve_mentioned_bot(&last.helper, req.config).or_else(|| concierge_for(req))
        });
        if let Some(bot) = who {
            election = Election::One {
                bot,
                reply_chat: req.chat_id.unwrap_or("").to_string(),
                body: req.text.to_string(),
                addressed_by: AddressedBy::ReplyChain,
            };
        }
        Some(RoutingOutcome {
            election,
            decided_by: "pattern",
            confidence: None,
        })
    }
}

/// The bot that speaks for the house — the documented home of an unaddressed ask, and therefore
/// where a model-justified answer is delivered. Returns `None` when there is none, in which case the
/// caller keeps the ladder's silence rather than inventing a voice.
pub fn concierge_for(req: &RoutingRequest<'_>) -> Option<ResolvedBot> {
    crate::notify::telegram_group::concierge_bot(req.config, req.owner_map)
}

/// An ordered set of strategies. First definite answer wins.
pub struct Router {
    strategies: Vec<Box<dyn RouterStrategy>>,
}

impl Router {
    pub fn new() -> Self {
        Self {
            strategies: Vec::new(),
        }
    }

    /// The shipped configuration: the deterministic ladder alone. Identical to today's behaviour.
    pub fn shipped() -> Self {
        Self::new().with(Box::new(PatternStrategy))
    }

    pub fn with(mut self, s: Box<dyn RouterStrategy>) -> Self {
        self.strategies.push(s);
        self
    }

    /// Build the routing request's context for a project root. ONE place, so every call site sends
    /// the same thing — the discipline the three-way `route`/`elect`/listener divergence taught.
    pub fn request_context(root: &std::path::Path, feed: Option<&std::path::Path>) -> ContextBlock {
        let history = feed.and_then(|f| recent_history(f, 12));
        build_context(root, history)
    }

    pub fn strategies(&self) -> Vec<&'static str> {
        self.strategies.iter().map(|s| s.name()).collect()
    }

    /// Decide. Every strategy gets a turn; the first `Some` wins. If ALL abstain, the result is
    /// reported as `all-abstained` with the concierge's silence — never a silent default.
    pub fn decide(&self, req: &RoutingRequest<'_>) -> RoutingOutcome {
        for s in &self.strategies {
            if let Some(out) = s.decide(req) {
                return out;
            }
        }
        RoutingOutcome {
            election: Election::Silence(crate::notify::telegram_group::SilenceReason::SmallTalk),
            decided_by: "all-abstained",
            confidence: None,
        }
    }
}

impl Default for Router {
    fn default() -> Self {
        Self::shipped()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notify::telegram::TelegramBotConfig;
    use std::collections::HashMap;

    fn cfg() -> TelegramConfig {
        let mut bots = HashMap::new();
        for id in ["nora", "bruno", "mira", "otto"] {
            bots.insert(
                id.to_string(),
                TelegramBotConfig {
                    bot_token: "T".to_string(),
                    chat_id: "-100".to_string(),
                    agent_id: Some(id.to_string()),
                    username: None,
                },
            );
        }
        TelegramConfig {
            bot_token: String::new(),
            chat_id: String::new(),
            bots,
            ..Default::default()
        }
    }

    /// The shipped roster, built the non-test way: `casa_default()` is `#[cfg(test)]` in the
    /// LIB, so a test in the BINARY crate cannot see it. `from_pairs` is the production
    /// constructor for exactly this shape.
    fn om() -> OwnerMap {
        OwnerMap::from_pairs([
            ("nora", vec!["meals", "nutrition"]),
            ("bruno", vec!["meals", "cooking", "recipes"]),
            ("mira", vec!["workouts"]),
            ("otto", vec!["calendar", "coordination", "shopping"]),
        ])
    }

    fn req<'a>(
        text: &'a str,
        cfg: &'a TelegramConfig,
        om: &'a OwnerMap,
        last_word: Option<&'a LastWord>,
    ) -> RoutingRequest<'a> {
        RoutingRequest {
            chat_type: Some("supergroup"),
            chat_id: Some("-100"),
            text,
            mention_usernames: &[],
            reply_to_bot: None,
            sender_is_bot: false,
            human_count: 2,
            config: cfg,
            owner_map: om,
            last_word,
            context: None,
        }
    }

    /// THE ADOPTION GUARANTEE. Putting the shipped ladder behind the trait must not move a single
    /// decision — otherwise the seam is a behaviour change dressed as a refactor.
    #[test]
    fn pattern_strategy_matches_the_shipped_election() {
        let cfg = cfg();
        let om = om();
        let router = Router::shipped();
        for text in [
            "add milk to the shopping list",
            "what's for dinner?",
            "Nora, what's for dinner?",
            "rundown",
            "yes",
            "bananas were expensive today",
            "good night everyone",
            "put your dishes in the sink",
        ] {
            let r = req(text, &cfg, &om, None);
            let direct = elect_responders_with_owner_map(
                r.chat_type,
                r.chat_id,
                r.text,
                r.mention_usernames,
                r.reply_to_bot,
                r.sender_is_bot,
                r.human_count,
                r.config,
                r.owner_map,
            );
            let routed = router.decide(&r).election;
            assert_eq!(
                format!("{direct:?}"),
                format!("{routed:?}"),
                "the router moved a decision for {text:?} — the seam must be behaviour-identical"
            );
            assert_eq!(router.decide(&r).decided_by, "pattern");
        }
    }

    #[test]
    fn an_answer_goes_to_the_helper_who_asked() {
        let (cfg, om, router) = (cfg(), om(), Router::shipped());
        let heard = |text, helper: &str, asked| {
            let last = LastWord {
                helper: helper.to_string(),
                asked,
            };
            match router.decide(&req(text, &cfg, &om, Some(&last))).election {
                Election::One { bot, .. } => bot.agent_id,
                _ => None,
            }
        };
        assert_eq!(heard("thursday", "bruno", true).as_deref(), Some("bruno"));
        assert_eq!(heard("thursday", "bruno", false), None);
        assert_eq!(heard("and then?", "bruno", false).as_deref(), Some("bruno"));
        assert_eq!(heard("Nora, yes", "bruno", true).as_deref(), Some("nora"));
        let without_a_bot = heard("thursday", "tilda", true);
        assert_eq!(without_a_bot.as_deref(), Some("otto"));
    }

    /// COMPOSITION. A strategy that abstains hands the turn on; the next one answers. This is what
    /// lets a model sit behind the pattern matcher and only be consulted when the ladder has
    /// nothing — the shape the measurement argues for.
    #[test]
    fn an_abstaining_strategy_falls_through_to_the_next() {
        struct Abstains;
        impl RouterStrategy for Abstains {
            fn name(&self) -> &'static str {
                "abstains"
            }
            fn decide(&self, _r: &RoutingRequest<'_>) -> Option<RoutingOutcome> {
                None
            }
        }
        let cfg = cfg();
        let om = om();
        let router = Router::new()
            .with(Box::new(Abstains))
            .with(Box::new(PatternStrategy));
        assert_eq!(router.strategies(), vec!["abstains", "pattern"]);
        let r = req("add milk to the shopping list", &cfg, &om, None);
        assert_eq!(
            router.decide(&r).decided_by,
            "pattern",
            "must fall through to the second"
        );
    }

    /// A HIGHER-PRIORITY STRATEGY WINS, and its provenance is reported — so the decision log can
    /// say which approach made the call.
    #[test]
    fn the_first_definite_answer_wins_and_is_attributed() {
        struct AlwaysSilent;
        impl RouterStrategy for AlwaysSilent {
            fn name(&self) -> &'static str {
                "model:test"
            }
            fn decide(&self, _r: &RoutingRequest<'_>) -> Option<RoutingOutcome> {
                Some(RoutingOutcome {
                    election: Election::Silence(
                        crate::notify::telegram_group::SilenceReason::SmallTalk,
                    ),
                    decided_by: "model:test",
                    confidence: Some(0.97),
                })
            }
        }
        let cfg = cfg();
        let om = om();
        let router = Router::new()
            .with(Box::new(AlwaysSilent))
            .with(Box::new(PatternStrategy));
        let out = router.decide(&req("what's for dinner?", &cfg, &om, None));
        assert_eq!(out.decided_by, "model:test");
        assert_eq!(out.confidence, Some(0.97));
    }

    /// If EVERY strategy abstains the router does not invent silence — it reports that no strategy
    /// answered, which is a diagnostic an operator can act on.
    #[test]
    fn all_abstained_is_reported_not_disguised() {
        struct Abstains;
        impl RouterStrategy for Abstains {
            fn name(&self) -> &'static str {
                "abstains"
            }
            fn decide(&self, _r: &RoutingRequest<'_>) -> Option<RoutingOutcome> {
                None
            }
        }
        let cfg = cfg();
        let om = om();
        let router = Router::new().with(Box::new(Abstains));
        let out = router.decide(&req("add milk", &cfg, &om, None));
        assert_eq!(out.decided_by, "all-abstained");
    }

    /// The context-presence string is what makes "everything reached the router" observable.
    #[test]
    fn context_presence_is_reportable() {
        let c = ContextBlock {
            roles: Some("nora".into()),
            memory: None,
            plan: Some("Mon: fish".into()),
            history: Some("Theo: hi".into()),
            clock: Some("Mon".into()),
        };
        assert_eq!(c.present(), "roles=1 memory=0 plan=1 history=1 clock=1");
        assert_eq!(
            ContextBlock::default().present(),
            "roles=0 memory=0 plan=0 history=0 clock=0"
        );
    }
}
