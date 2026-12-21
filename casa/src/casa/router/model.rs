//! Model-backed routing strategies, and the hybrid that makes them safe to turn on.
//!
//! DESIGN CONSTRAINT (the whole reason this file is shaped this way): a model must not be able to
//! TAKE AWAY an answer the deterministic ladder already gets right. Measured on 13,610 real and
//! generated turns, the rules are conservative and precise — their failure is that they go SILENT
//! on 12% of real asks (`reviews/EVAL-2026-09-30-routing-classifier.md`). So the model is consulted
//! on exactly one question, in exactly one place: **when the ladder would have said nothing.**
//!
//! That gives the switch a blast radius of zero on every message the house already handles, and it
//! degrades to today's behaviour whenever the model endpoint is down (which happened twice this
//! week, once as a network block).
//!
//! WHAT THE MODEL DECIDES: silence-vs-respond, nothing else. WHO answers stays with the ladder and
//! the owner map, so voice/ownership behaviour is unchanged.

use std::path::Path;
use std::time::{Duration, Instant};

use crate::notify::telegram_group::Election;

use super::{PatternStrategy, Router, RouterStrategy, RoutingOutcome, RoutingRequest};

/// Which engine answers the silence-boundary question.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelKind {
    /// `mmastrac/diffgemma serve` — native JEV: canvas seeded with noise, slot read. The standard.
    Jev,
    /// A capable autoregressive model (vllm-metal) via guided_choice + logprobs + order swap.
    Gemma4,
    /// **`djev` over LunaRoute** — the same Jev mechanism served remotely at POST /v1/systemone.
    /// No weights, no RAM floor, no GPU: a new machine needs network access only. The network
    /// dependency is covered by `on_unavailable`, which degrades to the ladder rather than silence.
    LunaRoute,
    /// **Any server that speaks the chat-completions protocol**: a provider on the internet, with
    /// its key, or a model on this computer (Ollama, llama.cpp, LM Studio, vLLM), without one. The
    /// house names the server and the model, so this route is tied to nobody.
    Chat,
}

impl ModelKind {
    fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "jev" | "diffgemma" => Some(Self::Jev),
            "gemma4" | "gemma" => Some(Self::Gemma4),
            "lunaroute" | "djev" => Some(Self::LunaRoute),
            "chat" | "openai" | "openai-compatible" => Some(Self::Chat),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Jev => "jev",
            Self::Gemma4 => "gemma4",
            Self::LunaRoute => "lunaroute",
            Self::Chat => "chat",
        }
    }
}

/// The COMPRESSED policy for the remote route.
///
/// The LunaRoute System One backend REJECTS an `instructions` block **past 2000 characters**, with
/// `systemone_invalid_request: the System One backend rejected the request as invalid` — an opaque
/// 400 that never names the limit or the field. Measured by bisection: 2000 chars accepted, 2001
/// rejected, a hard cut. It is CHARACTERS, not words and not tokens -- a 2000-char one-word filler
/// is accepted while a 1102-token block is accepted and a 500-token long-worded one is refused.
/// `state` is NOT capped (8000 chars accepted), so the family's message never competes for budget.
///
/// The local POLICY alone is 2480 chars -- over the cap before its examples (1328) or any context
/// block. So this shorter policy is not a preference, it is forced. Measured on the same 80 novel probes: **0/40 dropped, 0/40 false
/// alarms, accuracy 1.000** at 0.30 s per decision.
const POLICY_LUNAROUTE: &str = r#"You are the household's front desk. Decide ONE thing: does the house have something TO DO about this message?

YES — the assistants should respond — when:
- it is a request, question or instruction to the assistants, however terse: 'rundown', 'change wed to pesto', 'can you add wine';
- it asks the house to remember something: "don't let me forget my sister's birthday";
- it states a household need, constraint or errand: "we're out of coffee", "I'm away wednesday to friday", 'I need to drop the parcel at the post office';
- it asks about the house's state or supplies: "what's for dinner?", "what's in my calendar?";
- it asks the house a QUESTION about anything — the house can answer or hand it on: 'is the pool open on sunday', 'what time does the pharmacy close';
- it reports a FAULT or planned upkeep IN THE HOUSE, even as an observation: 'the boiler is making a weird noise', "the dishwasher isn't draining properly", 'we should get the gutters cleaned'.

NO — stay out — when:
- it is personal feeling or venting: 'my back is killing me', 'work has been mad lately';
- it is a bare observation with no fault and no request: 'the garden looks a mess', 'the supermarket was packed';
- it is one family member addressing another: 'can you pick up the kids';
- it is social noise: 'night', 'thanks', 'hey';
- it REPORTS something about people or places outside the house and asks nothing: "Jonas says he'll bring the wine", 'the coffee machine at work is broken', "it's meant to be warmer next week".

If a family member is ANSWERING a question the house asked, that is YES.

The single test: does the house have something TO DO? A request, a question, a fault at home, or a need — however casually worded — is YES. A feeling, a bare remark, or news about other people, is NO."#;

/// What counts as an ask — stated, because an undefined question gets a confidently wrong answer.
const POLICY: &str = "HOW TO DECIDE. You are the household's front desk. Decide whether the\n\
family should hear from the house about this message.\n\
\n\
Answer ASK when the house has something to do — act on it, log it, or answer it:\n\
  * a request, question or instruction addressed to the assistants, however terse ('rundown',\n\
    'plans for tomorrow?', 'change wed to pesto', 'can you add wine');\n\
  * a request to REMEMBER something ('my sister's birthday is the 12th, don't let me forget',\n\
    'remind me about the bins');\n\
  * a stated household need ('we're out of coffee', 'the fridge is empty', \"I'm out of eggs\");\n\
  * a question about the household's own state or supplies ('what's for dinner?', 'what's in my\n\
    calendar?', 'what's the best way to use up the sour cream');\n\
  * a constraint the house must hold ('I'm away wednesday to friday', 'keep sunday free');\n\
  * a FAULT or planned upkeep IN THE HOUSE, even stated as a plain observation, because the house\n\
    can at least flag it or arrange it ('the boiler is making a weird noise', 'the wifi keeps\n\
    dropping upstairs', 'the dishwasher isn't draining properly', 'we should get the gutters\n\
    cleaned before winter').\n\
\n\
Answer STAY_OUT for everything else:\n\
  * PERSONAL feeling or venting, even when the house could think of something to do about it\n\
    ('my back is killing me', \"I've got a headache coming on', 'I'm exhausted today', 'work has\n\
    been mad lately');\n\
  * a bare observation with no fault and no intent ('the garden looks a mess', 'the supermarket\n\
    was packed', 'it's meant to be warmer next week');\n\
  * one family member addressing another ('can you pick up the kids', 'put your dishes in the\n\
    sink');\n\
  * a remark ABOUT other people — reporting what someone said or will do — unless it asks the\n\
    house to do something ('Jonas says he'll bring the wine', \"she's starting her new job monday',\n\
    'he never listens', 'my sister is so annoying sometimes');\n\
  * social noise ('night', 'thanks', 'hey', 'good night everyone', '[BLANK_AUDIO]');\n\
  * matters OUTSIDE the house with no request attached — weather, opening hours, school term\n\
    dates, the car, a machine at someone's WORK ('the coffee machine at work is broken').\n\
\n\
If a family member is answering a question the house asked, that is ASK — the answer is ours.\n\
The dividing line is simple: does the house have something TO DO? A fault in the home or a request,\n\
however casually worded, is yes. A feeling, a bare remark, or the world outside is no.";

/// Worked examples. Nine of them, taken from the harness that measured the win.
const EXAMPLES: &str = "WORKED EXAMPLES:\n\
  add bananas to the list                       -> ASK\n\
  change wed to pesto                           -> ASK\n\
  what's for dinner?                            -> ASK\n\
  what's the best way to use up the sour cream  -> ASK\n\
  my sister's birthday is the 12th, don't let me forget -> ASK\n\
  remind me about the bins                      -> ASK\n\
  the boiler is making a weird noise            -> ASK   (a fault in the house)\n\
  the wifi keeps dropping upstairs              -> ASK   (a fault in the house)\n\
  the dishwasher isn't draining properly        -> ASK   (a fault in the house)\n\
  we should get the gutters cleaned             -> ASK   (planned upkeep)\n\
  I'm travelling wednesday to friday            -> ASK   (a constraint)\n\
  my back is killing me                         -> STAY_OUT   (personal venting)\n\
  the garden looks a mess                       -> STAY_OUT   (a bare observation, no fault)\n\
  the coffee machine at work is broken          -> STAY_OUT   (outside the house)\n\
  can you pick up the kids                      -> STAY_OUT   (to another family member)\n\
  good night everyone                           -> STAY_OUT   (social noise)\n\
  Jonas says he'll bring the wine                -> STAY_OUT   (about someone else)\n\
  she's starting her new job monday             -> STAY_OUT   (about someone else)";

/// `[router]` from `.wg/config.toml`. Every field has a default, so an absent block is the standard.
#[derive(Clone, Debug)]
pub struct RouterConfig {
    pub kind: ModelKind,
    pub endpoint: String,
    /// What to do when the endpoint cannot answer. `Pattern` is the ONLY safe value and is what
    /// "unavailable" maps to; the field exists so the intent is written down rather than implied.
    pub on_unavailable: Unavailable,
    /// Bearer token for a remote endpoint. Empty for a local server (which needs none).
    pub api_key: String,
    /// Below this probability the model abstains and the ladder's silence stands.
    pub min_confidence: f32,
    pub timeout: Duration,
    /// Whether the hybrid is enabled at all. `false` = the ladder alone (the pre-switch behaviour).
    pub enabled: bool,
    /// The model's name at a chat-completions server, which has many. The other engines are one
    /// model each and take no name.
    pub model: String,
    /// Whether a chat-completions server is asked how likely each letter was. Not every server
    /// can say, and some refuse a question that asks.
    pub logprobs: bool,
    /// The key is the shell's (`WG_ROUTER_API_KEY`) and not the file's, so only a house that was
    /// started from that shell has it.
    pub key_from_shell: bool,
    /// The name `strategy` gives when nobody knows it. Such a house asks no model.
    pub unknown_strategy: Option<String>,
    /// Whether a chat-completions server is told what the house knows: who works here, what it
    /// remembers, this week's plan and the last turns of the chat. Unsaid, it is told the message
    /// alone. See [`RouterConfig::tells_what_the_house_knows`].
    pub context: Option<bool>,
}

/// What a house that asks a model has to say about it and doesn't.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lacking {
    /// LunaRoute only refuses a house that has no key.
    Key,
    /// A chat-completions server has many models, and none of them is the obvious one.
    Model,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unavailable {
    /// Fall back to the deterministic ladder. Never to silence-by-default.
    Pattern,
}

impl Default for RouterConfig {
    fn default() -> Self {
        let api_key = std::env::var("WG_ROUTER_API_KEY").unwrap_or_default();
        Self {
            kind: ModelKind::Jev, // THE STANDARD (2026-10-02)
            endpoint: "http://127.0.0.1:8080".to_string(),
            key_from_shell: !api_key.is_empty(),
            api_key,
            on_unavailable: Unavailable::Pattern,
            min_confidence: 0.60,
            timeout: Duration::from_secs(8),
            enabled: true,
            model: String::new(),
            logprobs: false,
            unknown_strategy: None,
            context: None,
        }
    }
}

impl RouterConfig {
    /// Read `<root>/.wg/config.toml`'s `[router]` table.
    ///
    /// **NO `[router]` BLOCK => DISABLED.** This matters for two reasons and both are load-bearing:
    ///
    /// 1. **Hermeticity.** A scratch project root (every smoke scenario and every human flow) has no
    ///    `[router]` block, so it must not reach a model server. Before this default the router
    ///    silently pointed at `127.0.0.1:8080` from a scratch root, which stalled the human-flows
    ///    scenario for 21 minutes and made the suite depend on whether a server was up
    ///    (see `DEPLOY-ROUTERS-AND-NEXT-PASS.md` §6).
    /// 2. **Honesty.** "JEV is the standard" is then a line a household writes, not an implicit
    ///    default nobody can see. The kind still defaults to JEV; enabling is explicit.
    pub fn load(root: &Path) -> Self {
        let path = root.join(".wg").join("config.toml");
        let Ok(text) = std::fs::read_to_string(&path) else {
            return Self::default().disabled();
        };
        if !text.lines().any(|l| l.trim() == "[router]") {
            return Self::default().disabled();
        }
        Self::from_toml(&text)
    }

    /// The same configuration, switched off — used when no `[router]` block is present.
    fn disabled(mut self) -> Self {
        self.enabled = false;
        self
    }

    /// Parse the `[router]` table out of a config document. Deliberately minimal: the engine has no
    /// `toml` dependency here and the block is four scalars, so a hand parse keeps the blast radius
    /// small and is pinned by tests below.
    pub fn from_toml(text: &str) -> Self {
        let mut cfg = Self::default();
        let mut in_router = false;
        let mut asks_a_model = true;
        for line in text.lines() {
            let line = line.trim();
            if line.starts_with('[') {
                in_router = line == "[router]";
                continue;
            }
            if !in_router || line.starts_with('#') || line.is_empty() {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let v = value(v);
            match k.trim() {
                // `pattern` is the ladder alone. A name nobody knows is no reason to ask whatever
                // listens at the standard's address, so it means the same.
                "strategy" => match ModelKind::parse(v) {
                    Some(kind) => {
                        (cfg.kind, asks_a_model, cfg.unknown_strategy) = (kind, true, None)
                    }
                    None => {
                        asks_a_model = false;
                        cfg.unknown_strategy =
                            (!v.eq_ignore_ascii_case("pattern")).then(|| v.to_string());
                    }
                },
                "endpoint" => cfg.endpoint = v.to_string(),
                "api_key" => (cfg.api_key, cfg.key_from_shell) = (v.to_string(), false),
                "model" => cfg.model = v.to_string(),
                "logprobs" => {
                    cfg.logprobs = matches!(v.to_ascii_lowercase().as_str(), "true" | "yes" | "1")
                }
                "context" => {
                    cfg.context = match v.to_ascii_lowercase().as_str() {
                        "true" | "yes" | "1" => Some(true),
                        "false" | "no" | "0" => Some(false),
                        _ => None,
                    }
                }
                "enabled" => {
                    cfg.enabled = !matches!(v.to_ascii_lowercase().as_str(), "false" | "no" | "0")
                }
                "min_confidence" => {
                    if let Ok(f) = v.parse() {
                        cfg.min_confidence = f;
                    }
                }
                "timeout_secs" => {
                    if let Ok(s) = v.parse::<u64>() {
                        cfg.timeout = Duration::from_secs(s.max(1));
                    }
                }
                // Accepted and asserted, not silently ignored: the only legal value is `pattern`.
                "on_unavailable" => {
                    debug_assert_eq!(v, "pattern", "on_unavailable must be `pattern`")
                }
                _ => {}
            }
        }
        if !cfg.enabled {
            // Switched off, so whatever name it gives asks nothing and needs no telling.
            cfg.unknown_strategy = None;
        }
        cfg.enabled &= asks_a_model;
        cfg
    }

    /// What this kind of model can't be asked without, when the house doesn't say it.
    pub fn lacks(&self) -> Option<Lacking> {
        match self.kind {
            ModelKind::LunaRoute if self.api_key.is_empty() => Some(Lacking::Key),
            ModelKind::Chat if self.model.trim().is_empty() => Some(Lacking::Model),
            _ => None,
        }
    }

    /// Whether a chat-completions server gets, with a message, what the house knows about the
    /// family.
    ///
    /// Only when the house says `context = true`. It looks as if it had to make a better judge,
    /// and with a model that wasn't made for these blocks it made a worse one: in a house with a
    /// real family's helpers and memory, `qwen2.5:7b` left 10 of 40 requests unanswered when it was
    /// told the message alone and 16 when it was told what the house knows, the list of who works
    /// here doing most of it (2026-12-19; no answer where nobody asked, either way). So the message
    /// alone is what such a model gets, and nothing about the family leaves the house with it.
    /// `jev` was made for these blocks; it and `gemma4` are always told.
    pub fn tells_what_the_house_knows(&self) -> bool {
        self.context.unwrap_or(false)
    }

    /// The model that is asked, for the person who looks after the house.
    fn who(&self) -> String {
        match self.kind {
            ModelKind::Chat => format!("the model {} at {}", self.model.trim(), self.endpoint),
            kind => format!("{} at {}", kind.as_str(), self.endpoint),
        }
    }
}

/// What a line of the settings gives its key: without the quotes, and without a note behind it.
/// A `#` between the quotes belongs to the value.
fn value(written: &str) -> &str {
    let written = written.trim();
    for quote in ['"', '\''] {
        if let Some(rest) = written.strip_prefix(quote) {
            return rest.split_once(quote).map_or(rest, |(said, _)| said).trim();
        }
    }
    written
        .split_once('#')
        .map_or(written, |(said, _)| said)
        .trim()
}

/// The System One backend caps `instructions` at **2000** — measured by bisection: 2000 accepted,
/// 2001 rejected, a hard cut. `state` is not capped (8000 accepted). Over-length is answered with
/// the same opaque 400 an empty body gets, which any `?` in the caller turns into a silent
/// abstention.
///
/// **The cap is enforced in BYTES, deliberately, and the unit is not as settled as it looks.** The
/// bisection that produced 2000 was necessarily run with ASCII, where bytes and characters are the
/// same number, so it cannot distinguish them — the earlier note here asserting "characters, not
/// words and not tokens" was reading more into the measurement than it could carry. Bytes are the
/// conservative choice under either reading: if the backend counts characters, a byte cap merely
/// under-fills the budget for non-ASCII text, whereas if it counts bytes, a character cap
/// overflows into exactly the opaque 400 this cap exists to avoid. Under-filling costs a few
/// characters of policy; overflowing costs the model's whole opinion, silently.
///
/// That is not a hypothetical: it is precisely how this route first measured as 33/40 dropped — the
/// ladder's own number — with the model never heard from. So the cap is enforced HERE, in the open,
/// and an over-long policy is a visible truncation rather than an invisible no-opinion.
pub const REMOTE_INSTRUCTION_CAP: usize = 2000;

fn fit_remote_instructions(text: &str) -> String {
    if text.len() <= REMOTE_INSTRUCTION_CAP {
        return text.to_string();
    }
    // `text[..REMOTE_INSTRUCTION_CAP]` is a BYTE index, and a byte index at the cap need not fall
    // on a character boundary — when it does not, slicing PANICS instead of truncating. That is
    // not academic: POLICY_LUNAROUTE already carries em-dashes (3 bytes each) and sits ~200 bytes
    // under the cap, so the content class that triggers it is live and only the length is missing.
    // Walk back to the largest boundary at or below the cap first.
    let mut cap_byte = REMOTE_INSTRUCTION_CAP;
    while cap_byte > 0 && !text.is_char_boundary(cap_byte) {
        cap_byte -= 1;
    }
    let head = &text[..cap_byte];
    // `rfind` returns the byte offset of a match, which is itself a character boundary; the
    // fallback is one by construction. So both slices below are safe for any input.
    let cut = head
        .rfind('\n')
        .or_else(|| head.rfind(' '))
        .unwrap_or(cap_byte);
    eprintln!(
        "router: instructions are {} bytes ({} chars), over the remote {}-byte cap — truncated at {} (the policy needs compressing)",
        text.len(),
        text.chars().count(),
        REMOTE_INSTRUCTION_CAP,
        cut
    );
    text[..cut].to_string()
}

/// What a model made of a message.
#[derive(Clone, Debug, PartialEq)]
pub enum Heard {
    /// How likely it is that the house should respond.
    Likely(f32),
    /// A chat model that said one thing and then the other when its two choices changed places.
    Torn,
    /// Nothing that can be used, and why. That is for the person who looks after the house: while
    /// the family talks, every reason means the same, that the wording decides. The house's key is
    /// never in it.
    Nothing(String),
}

/// Why a model said nothing that can be used.
#[derive(Debug, PartialEq)]
enum Trouble {
    /// Nobody was there, or not in time.
    NoReply(&'static str),
    /// The server answered with this status instead, and said this about it.
    Status(u16, String),
    /// It answered, but not what a server of this kind says.
    Unread(&'static str),
    /// See [`Heard::Torn`].
    Torn,
}

impl Trouble {
    fn in_words(&self) -> String {
        let with = |trouble: String, said: &str| match said {
            "" => trouble,
            said => format!("{trouble}: \"{said}\""),
        };
        match self {
            Self::NoReply(why) => why.to_string(),
            Self::Status(status @ (401 | 403), _) => {
                format!("it refuses the house's key (HTTP {status})")
            }
            Self::Status(404, said) => with(
                "it knows no such address or model (HTTP 404)".to_string(),
                said,
            ),
            Self::Status(429, said) => with(
                "it takes no more questions for now (HTTP 429)".to_string(),
                said,
            ),
            Self::Status(status, said) if *status >= 500 => {
                with(format!("it has trouble of its own (HTTP {status})"), said)
            }
            Self::Status(status, said) => {
                with(format!("it refuses the question (HTTP {status})"), said)
            }
            Self::Unread(what) => format!("its answer can't be read ({what})"),
            Self::Torn => "it says one thing and then the other".to_string(),
        }
    }
}

/// What a server said about its refusal: on one line, and without the house's key.
fn what_it_said(body: &str, key: &str) -> String {
    let Ok(body) = serde_json::from_str::<serde_json::Value>(body) else {
        return String::new();
    };
    let said = [
        &body["error"]["message"],
        &body["error"],
        &body["message"],
        &body["detail"],
    ]
    .into_iter()
    .find_map(|one| one.as_str())
    .unwrap_or("");
    let mut said = said.split_whitespace().collect::<Vec<_>>().join(" ");
    if !key.is_empty() {
        said = said.replace(key, "…");
    }
    said.chars().take(160).collect()
}

/// What a model that takes a whole briefing is told: the policy, its worked examples, and what the
/// house knows.
///
/// THE POLICY AND THE EXAMPLES ARE LOAD-BEARING, not decoration. Without them the model is asked an
/// undefined question and answers with high confidence in the wrong direction — measured: "my
/// mother is visiting thursday, can we do something nice" came back p=0.009 (silent) at 0.99
/// confidence, i.e. confidently wrong. These are the exact strings the harness used to reach 0/40
/// dropped; omitting them was a shortcut.
fn briefing(context: Option<&super::ContextBlock>) -> String {
    let mut instructions = String::from(POLICY);
    instructions.push_str("\n\n");
    instructions.push_str(EXAMPLES);
    if let Some(c) = context {
        for block in [&c.roles, &c.memory, &c.plan, &c.history, &c.clock]
            .into_iter()
            .flatten()
        {
            if !block.trim().is_empty() {
                instructions.push('\n');
                instructions.push_str(block);
            }
        }
    }
    instructions
}

/// The two choices a chat model is given, named as the policy names them.
const CHOICE_ASK: &str = "ASK — the house has something to do";
const CHOICE_STAY_OUT: &str = "STAY_OUT — the house stays out of it";

/// Room for one letter and whatever a model wraps it in.
const CHAT_ANSWER_TOKENS: u32 = 16;

/// Where a chat-completions server takes its questions, from what `[router] endpoint` says.
///
/// Providers write their address in three ways and all three are taken: the bare server
/// (`http://127.0.0.1:11434`, as the other engines have it), the base that their own manuals give
/// (`https://api.openai.com/v1`, `https://openrouter.ai/api/v1`, a base without a `v1` in it), and
/// the whole address.
fn chat_address(endpoint: &str) -> String {
    let endpoint = endpoint.trim();
    if endpoint.contains("/chat/completions") {
        return endpoint.to_string();
    }
    let base = endpoint.trim_end_matches('/');
    let path = base
        .split_once("://")
        .map_or(base, |(_, rest)| rest)
        .split_once('/')
        .map_or("", |(_, path)| path);
    if path.is_empty() {
        format!("{base}/v1/chat/completions")
    } else {
        format!("{base}/chat/completions")
    }
}

/// What one answer of a chat model says about the letter A: how likely it was, when the server says
/// so (then the second part is true), else whether it is the letter that was written.
fn letter_a(answer: &serde_json::Value) -> Option<(f32, bool)> {
    let choice = &answer["choices"][0];
    if let Some(top) = choice["logprobs"]["content"][0]["top_logprobs"].as_array() {
        let (mut a, mut b) = (0.0f64, 0.0f64);
        for one in top {
            let likely = one["logprob"].as_f64().unwrap_or(-30.0).exp();
            match one["token"].as_str().unwrap_or("").trim() {
                "A" => a += likely,
                "B" => b += likely,
                _ => {}
            }
        }
        if a + b > 1e-9 {
            return Some(((a / (a + b)) as f32, true));
        }
    }
    let content = &choice["message"]["content"];
    let said = match content.as_array() {
        // Some servers give the text in parts.
        Some(parts) => parts
            .iter()
            .filter_map(|part| part["text"].as_str())
            .collect::<String>(),
        None => content.as_str()?.to_string(),
    };
    letter_in(&said).map(|letter| (if letter == 'A' { 1.0 } else { 0.0 }, false))
}

/// The letter a chat model answered with, whatever it wrote around it. `None` when it wrote both
/// or neither: an answer that has to be guessed at is no answer.
fn letter_in(said: &str) -> Option<char> {
    // What a model thought aloud before it answered is not its answer.
    let mut said = said.to_string();
    while let Some(from) = said.find("<think>") {
        let thought = said[from..].find("</think>")?; // it never finished thinking
        said.replace_range(from..from + thought + "</think>".len(), " ");
    }
    let words: Vec<&str> = said
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    if let [only] = words[..] {
        return match only {
            "A" | "a" => Some('A'),
            "B" | "b" => Some('B'),
            _ => None,
        };
    }
    match (words.contains(&"A"), words.contains(&"B")) {
        (true, false) => Some('A'),
        (false, true) => Some('B'),
        _ => None,
    }
}

/// One reading of a chat model: how likely it is that the house should respond, and whether the
/// model weighed that or only wrote a letter.
#[derive(Clone, Copy, Debug)]
struct Reading {
    ask: f32,
    weighed: bool,
}

/// Asks one model whether the house should respond. It never guesses: what it could not find out
/// is no opinion, and then the wording decides.
pub struct ModelClient {
    cfg: RouterConfig,
}

/// One question to the model, on the thread that asks it. See [`ModelClient::hear`].
struct Asking<'a> {
    cfg: &'a RouterConfig,
    http: reqwest::blocking::Client,
}

impl ModelClient {
    pub fn new(cfg: RouterConfig) -> Option<Self> {
        // LunaRoute only refuses a house without a key, and a chat-completions server one that
        // names no model: so neither needs to hear what the family says.
        if !cfg.enabled || cfg.lacks().is_some() {
            return None;
        }
        Some(Self { cfg })
    }

    /// `Some(respond)` when the model is confident; `None` on any failure or low confidence.
    ///
    /// Returns the confidence alongside so the decision log can carry it.
    pub fn classify(
        &self,
        text: &str,
        context: Option<&super::ContextBlock>,
    ) -> Option<(bool, f32)> {
        let Heard::Likely(p) = self.hear(text, context) else {
            return None;
        };
        let sure = if p >= 0.5 { p } else { 1.0 - p };
        (sure >= self.cfg.min_confidence).then_some((p >= 0.5, sure))
    }

    /// What the model makes of a message, whether or not that is enough to go by.
    ///
    /// It is asked from a thread of its own. The house listens to Telegram on an async runtime,
    /// and the client that waits for an answer may be neither made nor used on a thread of that:
    /// a debug build panics there. So whoever calls this waits here, wherever they are.
    pub fn hear(&self, text: &str, context: Option<&super::ContextBlock>) -> Heard {
        std::thread::scope(|threads| {
            threads
                .spawn(|| self.hear_on_this_thread(text, context))
                .join()
                .unwrap_or_else(|_| Heard::Nothing("asking it went wrong".to_string()))
        })
    }

    fn hear_on_this_thread(&self, text: &str, context: Option<&super::ContextBlock>) -> Heard {
        let http = reqwest::blocking::Client::builder()
            .timeout(self.cfg.timeout)
            .build();
        let Ok(http) = http else {
            return Heard::Nothing("this computer can't ask anybody".to_string());
        };
        let asking = Asking {
            cfg: &self.cfg,
            http,
        };
        let heard = match self.cfg.kind {
            ModelKind::Jev => asking.hear_jev(text, context),
            ModelKind::Gemma4 => asking.hear_gemma4(text, context),
            ModelKind::LunaRoute => asking.hear_lunaroute(text, context),
            ModelKind::Chat => asking.hear_chat(text, context),
        };
        match heard {
            Ok(p) => Heard::Likely(p),
            Err(Trouble::Torn) => Heard::Torn,
            Err(trouble) => Heard::Nothing(trouble.in_words()),
        }
    }
}

impl Asking<'_> {
    /// Sends one question and reads what comes back.
    fn exchange(
        &self,
        question: reqwest::blocking::RequestBuilder,
    ) -> Result<serde_json::Value, Trouble> {
        let answer = question.send().map_err(|error| {
            Trouble::NoReply(if error.is_timeout() {
                "it did not answer in time"
            } else {
                "it could not be reached"
            })
        })?;
        let status = answer.status();
        if !status.is_success() {
            let said = what_it_said(&answer.text().unwrap_or_default(), &self.cfg.api_key);
            return Err(Trouble::Status(status.as_u16(), said));
        }
        answer.json().map_err(|_| Trouble::Unread("it is not JSON"))
    }

    /// The schema API: the answer template is seeded into the canvas with each label slot as noise,
    /// and the distribution is read at the slot (vLLM #57250's mechanism). The server also returns
    /// `entropy`; we abstain when it is high rather than pretending to be sure.
    fn hear_jev(&self, text: &str, context: Option<&super::ContextBlock>) -> Result<f32, Trouble> {
        let schema = serde_json::json!({
            "questions": [{
                "id": "house", "type": "choice", "instructions": briefing(context),
                "options": [{"name": "respond"}, {"name": "stay_out"}],
            }]
        });
        let body = serde_json::json!({
            "messages": [
                {"role": "system", "content": schema.to_string()},
                {"role": "user", "content": serde_json::json!({"message": text}).to_string()},
            ]
        });
        let v = self.exchange(
            self.http
                .post(format!(
                    "{}/v1/chat/completions",
                    self.cfg.endpoint.trim_end_matches('/')
                ))
                .json(&body),
        )?;
        let content = v["choices"][0]["message"]["content"]
            .as_str()
            .ok_or(Trouble::Unread("there is no text in it"))?;
        let parsed: serde_json::Value = serde_json::from_str(content)
            .map_err(|_| Trouble::Unread("its text is not the sheet that was to be filled in"))?;
        parsed["answers"]["house"]["probabilities"]["respond"]
            .as_f64()
            .map(|p| p as f32)
            .ok_or(Trouble::Unread("there is no probability in it"))
    }

    /// **`djev` over LunaRoute** — the Jev interface, verified against the live API.
    ///
    /// The shape was discovered from the endpoint's own validation (it names the field it
    /// rejects): `questions` is an OBJECT keyed by id, a question needs `type`, `noul` is the
    /// yes/no arm and returns P(yes) directly, and the policy/context belongs in `instructions`.
    /// Same policy text and same ContextBlock as the local engines — only the transport differs.
    fn hear_lunaroute(
        &self,
        text: &str,
        context: Option<&super::ContextBlock>,
    ) -> Result<f32, Trouble> {
        // The COMPRESSED policy ONLY: 1785 chars, 215 under the backend's 2000-character cap. The local
        // policy is 2480 chars by itself, so it, its examples and the context block all have to stay
        // out: appending them here is an HTTP 400, and then the model has no opinion. That is
        // exactly how the remote route first measured as 33/40 dropped — the ladder's own number,
        // with the model never heard from.
        let instructions = fit_remote_instructions(&String::from(POLICY_LUNAROUTE));
        let _ = context; // the remote route cannot carry the context block; the policy stands alone
        let body = serde_json::json!({
            "model": "djev",
            "state": text,
            "questions": { "house": { "type": "noul", "instructions": instructions } }
        });
        let mut req = self
            .http
            .post(format!(
                "{}/v1/systemone",
                self.cfg.endpoint.trim_end_matches('/')
            ))
            .json(&body);
        if !self.cfg.api_key.is_empty() {
            req = req.bearer_auth(&self.cfg.api_key);
        }
        self.exchange(req)?["answers"]["house"]["noul"]
            .as_f64()
            .map(|p| p as f32)
            .ok_or(Trouble::Unread("there is no probability in it"))
    }

    /// **Any server that speaks the chat-completions protocol**, whoever runs it.
    ///
    /// It is asked for one letter, twice, with its two choices changing places: without that the
    /// answer says which letter a model likes (see the autoregressive path below). Two same answers
    /// are the answer, and two different ones are none. A server that says how likely each letter
    /// was (`logprobs = true`) is believed as far as it is sure, like the other engines.
    ///
    /// The whole briefing goes into ONE message of the user's, because a `system` message is not
    /// something every model's template takes. It comes first and is the same every time, so a
    /// server that keeps what it has read reads only the family's message anew.
    fn hear_chat(&self, text: &str, context: Option<&super::ContextBlock>) -> Result<f32, Trouble> {
        let briefing = briefing(context.filter(|_| self.cfg.tells_what_the_house_knows()));
        // Two readings, and each may be asked for a second time: all of it in the time that two
        // questions may take.
        let until = Instant::now() + self.cfg.timeout * 2;
        let first = self.read_chat(&briefing, text, true, until)?;
        let second = self.read_chat(&briefing, text, false, until)?;
        if first.weighed && second.weighed {
            return Ok((first.ask + second.ask) / 2.0);
        }
        match (first.ask >= 0.5, second.ask >= 0.5) {
            (true, true) => Ok(1.0),
            (false, false) => Ok(0.0),
            _ => Err(Trouble::Torn),
        }
    }

    /// One reading: the question with ASK as its first choice or as its second.
    fn read_chat(
        &self,
        briefing: &str,
        text: &str,
        ask_first: bool,
        until: Instant,
    ) -> Result<Reading, Trouble> {
        let (a, b) = if ask_first {
            (CHOICE_ASK, CHOICE_STAY_OUT)
        } else {
            (CHOICE_STAY_OUT, CHOICE_ASK)
        };
        let question = format!(
            "{briefing}\n\nA message arrives in the family chat:\n<<<\n{text}\n>>>\nWhich is it?\n\
             A) {a}\nB) {b}\nAnswer with the single letter A or B, and nothing else."
        );
        let plain = serde_json::json!({
            "model": self.cfg.model.trim(),
            "messages": [{"role": "user", "content": question}],
        });
        let mut limited = plain.clone();
        limited["temperature"] = 0.into();
        limited["max_tokens"] = CHAT_ANSWER_TOKENS.into();
        if self.cfg.logprobs {
            limited["logprobs"] = true.into();
            limited["top_logprobs"] = 5.into();
        }
        let first = match self.ask_chat(&limited, until) {
            Ok(answer) => letter_a(&answer),
            Err(Trouble::Status(400 | 422, _)) => None,
            Err(other) => return Err(other),
        };
        // Some servers refuse the limits, and a model that thinks aloud before it answers runs
        // into them. So once more, with nothing but the question.
        let (a, weighed) = match first {
            Some(reading) => reading,
            None => letter_a(&self.ask_chat(&plain, until)?)
                .ok_or(Trouble::Unread("its answer is neither A nor B"))?,
        };
        Ok(Reading {
            ask: if ask_first { a } else { 1.0 - a },
            weighed,
        })
    }

    fn ask_chat(
        &self,
        body: &serde_json::Value,
        until: Instant,
    ) -> Result<serde_json::Value, Trouble> {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(Trouble::NoReply("it did not answer in time"));
        }
        let mut question = self
            .http
            .post(chat_address(&self.cfg.endpoint))
            .timeout(left.min(self.cfg.timeout))
            .json(body);
        if !self.cfg.api_key.is_empty() {
            question = question.bearer_auth(&self.cfg.api_key);
        }
        self.exchange(question)
    }

    /// The autoregressive path. Two reads with the options swapped, averaged — without that the
    /// readout measures the model's preference between `A` and `B` rather than the message
    /// (measured: 1.5B answered B to everything, 7B answered A to everything).
    fn hear_gemma4(
        &self,
        text: &str,
        context: Option<&super::ContextBlock>,
    ) -> Result<f32, Trouble> {
        let ask = "it is addressed to the household's assistants and they should respond";
        let stay = "it is one family member talking to another, and the assistants should stay out";
        let mut first = None;
        for order in [(ask, stay), (stay, ask)] {
            let mut prompt = format!(
                "A message arrives in the family chat. Which is true?\nA) {}\nB) {}\n\
                 Answer with a single letter, A or B.\nMessage: {text}",
                order.0, order.1
            );
            if let Some(c) = context {
                for block in [&c.roles, &c.memory, &c.plan, &c.history, &c.clock]
                    .into_iter()
                    .flatten()
                {
                    if !block.trim().is_empty() {
                        prompt.push('\n');
                        prompt.push_str(block);
                    }
                }
            }
            let body = serde_json::json!({
                "model": "gemma", "max_tokens": 1, "temperature": 0.0,
                "logprobs": true, "top_logprobs": 5, "guided_choice": ["A", "B"],
                "messages": [{"role": "user", "content": prompt}],
            });
            let v = self.exchange(
                self.http
                    .post(format!(
                        "{}/v1/chat/completions",
                        self.cfg.endpoint.trim_end_matches('/')
                    ))
                    .json(&body),
            )?;
            let top = v["choices"][0]["logprobs"]["content"][0]["top_logprobs"]
                .as_array()
                .ok_or(Trouble::Unread(
                    "it does not say how likely each letter was",
                ))?;
            let mut pa = 0.0f64;
            let mut pb = 0.0f64;
            for e in top {
                let tok = e["token"].as_str().unwrap_or("").trim();
                let lp = e["logprob"].as_f64().unwrap_or(-30.0);
                if tok == "A" {
                    pa = lp.exp();
                } else if tok == "B" {
                    pb = lp.exp();
                }
            }
            if pa + pb <= 1e-9 {
                return Err(Trouble::Unread("its answer is neither A nor B"));
            }
            let got = pa / (pa + pb);
            let p_ask = if order.0 == ask { got } else { 1.0 - got };
            first = Some(match first {
                None => p_ask,
                Some(prev) => (prev + p_ask) / 2.0,
            });
        }
        first
            .map(|p_ask| p_ask as f32)
            .ok_or(Trouble::Unread("it was not read"))
    }
}

/// The hybrid: the ladder decides first, the model is consulted **only when the ladder is silent**.
///
/// This ordering is the safety property. Every message the house already handles never reaches the
/// model, so turning the switch on cannot take an answer away; and if the model is unreachable the
/// strategy returns `None`, the ladder's silence stands, and behaviour is exactly today's.
pub struct HybridStrategy {
    client: Option<ModelClient>,
    ladder: PatternStrategy,
}

impl HybridStrategy {
    pub fn new(cfg: RouterConfig) -> Self {
        Self {
            client: ModelClient::new(cfg),
            ladder: PatternStrategy,
        }
    }
}

impl RouterStrategy for HybridStrategy {
    fn name(&self) -> &'static str {
        "hybrid(silence->model)"
    }

    fn decide(&self, req: &RoutingRequest<'_>) -> Option<RoutingOutcome> {
        // 1. The ladder decides. If it has anything to say, it wins, unchanged.
        let from_ladder = self.ladder.decide(req)?;
        if !matches!(from_ladder.election, Election::Silence(_)) {
            return Some(from_ladder);
        }
        // 2. Silence — the one band the model exists for.
        let Some(client) = self.client.as_ref() else {
            return Some(from_ladder); // no model configured/reachable: today's behaviour
        };
        let Some((respond, conf)) = client.classify(req.text, req.context) else {
            return Some(from_ladder); // low confidence or failure: the silence stands
        };
        if !respond {
            return Some(from_ladder);
        }
        // 3. The model says the house should answer. It says WHETHER, never who. Who of the house
        //    is the same question as where the wording itself says the house is meant, and it is
        //    asked of the same rule: what a meal is, is read out by the kitchen; anything else
        //    that a helper has is answered by that helper; what nobody has, by the concierge.
        //    Until 2026-12-20 it was always the concierge here, so "can you tell me what's for
        //    dinner?" and "can you suggest a dinner for Thursday?" had one answerer where the
        //    model let the house in and another where the wording did.
        //    The website's lane asks it too, of a line the group would leave to the family.
        let Some((bot, addressed_by)) =
            crate::notify::telegram_group::voice_of_the_house(req.text, req.config, req.owner_map)
        else {
            return Some(from_ladder);
        };
        Some(RoutingOutcome {
            election: Election::One {
                bot,
                reply_chat: req.chat_id.unwrap_or("").to_string(),
                body: req.text.to_string(),
                addressed_by,
            },
            decided_by: "model",
            confidence: Some(conf),
        })
    }
}

/// Build the router from config. **JEV is the standard**; the ladder is always present as the
/// fallback, and an unavailable model degrades to it rather than to silence.
pub fn router_from_config(root: &Path) -> Router {
    let cfg = RouterConfig::load(root);
    let mut r = Router::new().with(Box::new(HybridStrategy::new(cfg)));
    r = r.with(Box::new(PatternStrategy));
    r
}

/// Sentences that every house takes the same way: the house has something to do about the first
/// two and nothing about the last two. They are made up, so that trying a model tells it nothing
/// about a family. They show whether a model can be asked and whether it is of any use; how good
/// it is takes more sentences than these (docs/48 §3).
const PLAIN: [(&str, bool); 4] = [
    ("we're out of coffee", true),
    ("can someone remind me about the bins tomorrow", true),
    ("good night everyone", false),
    ("work has been mad lately", false),
];

/// Asks the model that this house asks, and says what came of it (`casa-wg try-router`).
///
/// While the family talks, a model that can't be asked and one that would stay out look the same:
/// the house says nothing. So this asks it in the open. Without a message it gets a few plain
/// sentences, and an error says that it doesn't answer, or that it answers and gets them wrong.
/// With a message, the answer is what it makes of that one message.
pub fn try_router(root: &Path, message: Option<&str>) -> anyhow::Result<String> {
    let cfg = RouterConfig::load(root);
    if let Some(named) = &cfg.unknown_strategy {
        anyhow::bail!(
            "[router] in .wg/config.toml names the strategy \"{named}\", which nobody knows, so no model is asked (docs/48)."
        );
    }
    if !cfg.enabled {
        return Ok(
            "no model is asked who is meant: the wording of a message decides alone.".to_string(),
        );
    }
    match cfg.lacks() {
        Some(Lacking::Key) => anyhow::bail!(
            "the house is set to ask LunaRoute where the wording of a message doesn't say, but has no key for it, so it never asks. Put api_key = \"…\" under [router] in .wg/config.toml (docs/48)."
        ),
        Some(Lacking::Model) => anyhow::bail!(
            "the house is set to ask a model at {} where the wording of a message doesn't say, but doesn't name the model, so it never asks. Put model = \"…\" under [router] in .wg/config.toml (docs/48).",
            cfg.endpoint
        ),
        None => {}
    }
    let (who, bar) = (cfg.who(), cfg.min_confidence);
    let from_shell = cfg.key_from_shell;
    let Some(client) = ModelClient::new(cfg) else {
        anyhow::bail!("{who} can't be asked from this computer.");
    };
    // What the model is told about the house when the family writes, so that this is the same
    // question.
    let knows = super::Router::request_context(root, None);
    let sure = |p: f32| if p >= 0.5 { p } else { 1.0 - p };

    if let Some(message) = message {
        return match client.hear(message, Some(&knows)) {
            Heard::Nothing(why) => anyhow::bail!("{who} doesn't answer: {why}."),
            Heard::Torn => Ok(format!(
                "{who} says one thing about that and then the other, so the wording decides."
            )),
            Heard::Likely(p) if sure(p) < bar => Ok(format!(
                "{who} is not sure about that ({:.2}, and it takes {bar:.2}), so the wording decides.",
                sure(p)
            )),
            Heard::Likely(p) if p >= 0.5 => Ok(format!(
                "{who} would have the house answer that ({:.2}).",
                sure(p)
            )),
            Heard::Likely(p) => Ok(format!(
                "{who} would have the house stay out of that ({:.2}).",
                sure(p)
            )),
        };
    }

    // What it would do wrong, in words; and how often it gets a plain request right, answers where
    // nobody asked, or can't say.
    let (mut wrong, mut heard, mut butts_in, mut unsure) = (Vec::new(), 0, 0, 0);
    for (plain, ours) in PLAIN {
        match client.hear(plain, Some(&knows)) {
            Heard::Nothing(why) => anyhow::bail!(
                "{who} doesn't answer: {why}. So the wording of a message alone decides whether the house is meant (docs/48)."
            ),
            Heard::Likely(p) if sure(p) >= bar => match (ours, p >= 0.5) {
                (true, true) => heard += 1,
                (true, false) => wrong.push(format!("stay out of \"{plain}\"")),
                (false, true) => {
                    butts_in += 1;
                    wrong.push(format!("answer \"{plain}\""));
                }
                (false, false) => {}
            },
            Heard::Torn | Heard::Likely(_) => unsure += 1,
        }
    }
    let not_sure = format!(
        "it is not sure about {unsure} of {} plain sentences",
        PLAIN.len()
    );
    if unsure == PLAIN.len() {
        anyhow::bail!(
            "{who} answers, but it is sure about none of {unsure} plain sentences, so the wording of a message decides anyway (docs/48)."
        );
    }
    // The one mistake that a family can't live with is an answer where nobody asked. And a model
    // that never has the house answer changes nothing. Leaving one plain request is less than
    // either: such a model still hears what the wording doesn't, and it is said below.
    if butts_in > 0 || heard == 0 {
        let does = match (wrong.is_empty(), unsure) {
            (false, 0) => format!("it would {}", wrong.join(" and ")),
            (false, _) => format!("it would {}, and {not_sure}", wrong.join(" and ")),
            // Nothing wrong, and no request heard: it can't say about any of them.
            (true, _) => format!("{not_sure}, and every request is among them"),
        };
        anyhow::bail!(
            "{who} answers, but {does}. So it is no help in telling who is meant (docs/48)."
        );
    }
    let mut says = format!(
        "{who} is asked where the wording of a message doesn't say who is meant, and it answers"
    );
    let mut though: Vec<String> = wrong.iter().map(|w| format!("it would {w}")).collect();
    if unsure > 0 {
        though.push(not_sure);
    }
    if !though.is_empty() {
        says += &format!(", though {}", though.join(" and "));
    }
    if from_shell {
        says += " — with the key of this shell (WG_ROUTER_API_KEY), which only a house started from here has";
    }
    Ok(says + ".")
}

#[cfg(test)]
mod tests {
    /// The cap is the backend's, and the shipped policy must fit inside it. If someone grows the
    /// policy past the cap, this fails rather than the route silently abstaining in production.
    #[test]
    fn the_shipped_remote_policy_fits_the_backends_cap() {
        // Bytes, not characters: that is the unit the cap is enforced in, and the message used
        // to say "chars" while printing a byte count — the same conflation the panic came from.
        assert!(
            POLICY_LUNAROUTE.len() <= REMOTE_INSTRUCTION_CAP,
            "POLICY_LUNAROUTE is {} bytes ({} chars), over the {}-byte cap — compress it",
            POLICY_LUNAROUTE.len(),
            POLICY_LUNAROUTE.chars().count(),
            REMOTE_INSTRUCTION_CAP
        );
    }

    #[test]
    fn an_overlong_block_is_truncated_visibly_not_dropped() {
        let long = "every day. ".repeat(400);
        let fitted = fit_remote_instructions(&long);
        assert!(fitted.len() <= REMOTE_INSTRUCTION_CAP);
        assert!(
            long.starts_with(&fitted),
            "truncation, not corruption of the text"
        );
    }

    /// The case the test above cannot reach, and the reason it could not: its input is pure
    /// ASCII, where every byte index is a character boundary. Slicing at the byte cap only
    /// panics when the cap lands INSIDE a multi-byte character, so an ASCII-only truncation test
    /// leaves the whole panic path unexercised. This fixture straddles the cap on purpose.
    #[test]
    fn an_overlong_policy_whose_cap_lands_mid_character_truncates_instead_of_panicking() {
        // 1999 ASCII bytes, then 'é' (2 bytes) from byte 1999 — so byte 2000 is é's SECOND byte
        // and is not a character boundary.
        let mut long = "a ".repeat(999); // 1998 bytes, ends on a space
        long.push('x'); // 1999
        long.push_str(&"é".repeat(600)); // straddles the cap, and pushes well past it
        assert!(
            !long.is_char_boundary(REMOTE_INSTRUCTION_CAP),
            "fixture is pointless unless the cap really lands mid-character",
        );
        assert!(
            long.len() > REMOTE_INSTRUCTION_CAP,
            "fixture must be over the cap"
        );

        // Before the fix this line panicked: "byte index 2000 is not a char boundary".
        let fitted = fit_remote_instructions(&long);

        assert!(
            long.starts_with(&fitted),
            "truncation, not corruption of the text"
        );
        assert!(
            fitted.len() <= REMOTE_INSTRUCTION_CAP,
            "must respect the byte cap"
        );
        // The result is a valid &str by construction if we got here, but pin the boundary too:
        // a cut mid-character would have been a panic, never a silently bad string.
        assert!(
            long.is_char_boundary(fitted.len()),
            "cut on a character boundary"
        );
    }

    /// A non-ASCII policy must still be cut at a WORD break, not merely at a safe boundary — the
    /// boundary walk-back must not quietly defeat the \n/space preference.
    #[test]
    fn a_non_ascii_truncation_still_prefers_a_word_break() {
        let mut long = "mangiamo insieme ".repeat(150); // 2550 bytes, spaces throughout
        long.push_str(&"è".repeat(100));
        let fitted = fit_remote_instructions(&long);
        assert!(
            fitted.ends_with("insieme") || fitted.ends_with("mangiamo"),
            "expected a cut on a word break, got tail {:?}",
            &fitted[fitted.len().saturating_sub(24)..],
        );
    }

    use super::super::{PatternStrategy, RouterStrategy, RoutingRequest};
    use super::*;
    use crate::notify::ownership::OwnerMap;
    use crate::notify::telegram::TelegramBotConfig;
    use crate::notify::telegram_group::AddressedBy;
    use std::collections::HashMap;

    fn cfg() -> crate::notify::telegram::TelegramConfig {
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
        crate::notify::telegram::TelegramConfig {
            bot_token: String::new(),
            chat_id: String::new(),
            bots,
            ..Default::default()
        }
    }
    fn om() -> OwnerMap {
        OwnerMap::from_pairs([
            ("nora", vec!["meals", "nutrition"]),
            ("otto", vec!["calendar", "coordination", "shopping"]),
        ])
    }
    fn req<'a>(
        text: &'a str,
        c: &'a crate::notify::telegram::TelegramConfig,
        o: &'a OwnerMap,
    ) -> RoutingRequest<'a> {
        RoutingRequest {
            chat_type: Some("supergroup"),
            chat_id: Some("-100"),
            text,
            mention_usernames: &[],
            reply_to_bot: None,
            sender_is_bot: false,
            human_count: 2,
            config: c,
            owner_map: o,
            last_word: None,
            context: None,
        }
    }

    /// JEV IS THE STANDARD: an absent `[router]` block yields kind=Jev.
    #[test]
    fn the_standard_is_jev_and_absent_config_takes_it() {
        let d = RouterConfig::default();
        assert_eq!(d.kind, ModelKind::Jev, "JEV is the standard (2026-10-02)");
        assert_eq!(d.endpoint, "http://127.0.0.1:8080");
        assert_eq!(d.on_unavailable, Unavailable::Pattern);
        // no file on disk -> defaults, not an error
        // NO CONFIG => DISABLED: a scratch root must never reach a live model server.
        let from_missing = RouterConfig::load(Path::new("/nonexistent-root"));
        assert_eq!(
            from_missing.kind,
            ModelKind::Jev,
            "the standard is still JEV"
        );
        assert!(
            !from_missing.enabled,
            "and it is OFF until a household enables it explicitly"
        );
        assert!(
            ModelClient::new(from_missing).is_none(),
            "so no client can be built"
        );
    }

    #[test]
    fn the_router_block_is_parsed() {
        let c = RouterConfig::from_toml(
            "[router]\nstrategy = \"gemma4\"\nendpoint = \"http://x:1\"\nenabled = false\nmin_confidence = 0.8\ntimeout_secs = 3\n",
        );
        assert_eq!(c.kind, ModelKind::Gemma4);
        assert_eq!(c.endpoint, "http://x:1");
        assert!(!c.enabled);
        assert_eq!(c.min_confidence, 0.8);
        assert_eq!(c.timeout, Duration::from_secs(3));
        // What docs/48 shows can be pasted as it stands there, with its notes.
        let noted = RouterConfig::from_toml(
            "[router]\nstrategy       = \"lunaroute\"          # pattern | jev | gemma4 | lunaroute\nendpoint = 'https://x.example'\napi_key        = \"a#b\"   # remote only\nenabled        = true   # yes\nmin_confidence = 0.70                             # below this the model abstains\ntimeout_secs   = 5 # seconds\non_unavailable = \"pattern\"                        # the only legal value\n",
        );
        assert_eq!(noted.kind, ModelKind::LunaRoute);
        assert_eq!(noted.endpoint, "https://x.example");
        assert_eq!(noted.api_key, "a#b", "a # between the quotes is the key's");
        assert!(noted.enabled);
        assert_eq!(noted.min_confidence, 0.70);
        assert_eq!(noted.timeout, Duration::from_secs(5));
        // `pattern` asks no model, wherever the line stands, and neither does a name nobody knows.
        for alone in [
            "[router]\nstrategy = \"pattern\"\nenabled = true\n",
            "[router]\nenabled = true\nendpoint = \"http://x:1\"\nstrategy = \"Pattern\"\n",
            "[router]\nstrategy = \"lunarout\"\nenabled = true\n",
        ] {
            let alone = RouterConfig::from_toml(alone);
            assert!(!alone.enabled);
            assert!(ModelClient::new(alone).is_none());
        }
        assert!(RouterConfig::from_toml("[router]\nendpoint = \"http://x:1\"\n").enabled);
        // a different table must not leak into ours
        let other = RouterConfig::from_toml("[agent]\nstrategy = \"gemma4\"\n");
        assert_eq!(
            other.kind,
            ModelKind::Jev,
            "keys outside [router] are ignored"
        );
    }

    /// THE SAFETY PROPERTY, part 1: a message the ladder already answers never reaches the model.
    /// Proved by pointing the client at a port that CANNOT answer — if the ladder's answer came
    /// through unchanged, the model was never consulted.
    #[test]
    fn the_ladder_wins_before_the_model_is_ever_asked() {
        let (c, o) = (cfg(), om());
        let h = HybridStrategy::new(RouterConfig {
            endpoint: "http://127.0.0.1:9".into(),
            ..Default::default()
        });
        let r = req("add milk to the shopping list", &c, &o);
        let ladder = PatternStrategy.decide(&r).unwrap();
        let hybrid = h.decide(&r).unwrap();
        assert_eq!(
            format!("{:?}", ladder.election),
            format!("{:?}", hybrid.election)
        );
        assert_eq!(
            hybrid.decided_by, "pattern",
            "the ladder answered; the model was not consulted"
        );
    }

    /// THE SAFETY PROPERTY, part 2: an UNREACHABLE model degrades to the ladder's silence, never to
    /// a dropped request and never to a crash. This is the egress-outage case.
    #[test]
    fn an_unreachable_model_degrades_to_the_ladder_not_to_a_loss() {
        let (c, o) = (cfg(), om());
        let h = HybridStrategy::new(RouterConfig {
            endpoint: "http://127.0.0.1:9".into(),
            ..Default::default()
        });
        let r = req("the boiler is making a weird noise at night", &c, &o);
        let out = h.decide(&r).unwrap();
        assert_eq!(
            out.decided_by, "pattern",
            "unavailable -> the ladder's answer stands"
        );
        assert!(matches!(out.election, Election::Silence(_)));
    }

    /// A disabled switch is inert: no client is built at all, so no request can be made.
    #[test]
    fn a_disabled_switch_makes_no_client() {
        assert!(
            ModelClient::new(RouterConfig {
                enabled: false,
                ..Default::default()
            })
            .is_none()
        );
    }

    /// What a pretend model server was asked.
    #[derive(Clone, Debug)]
    struct Asked {
        path: String,
        bearer: Option<String>,
        body: serde_json::Value,
    }

    type AllAsked = std::sync::Arc<std::sync::Mutex<Vec<Asked>>>;

    /// A model server for one test, on this computer alone: it answers every request with what
    /// `reply` makes of it, and keeps what it was asked.
    fn pretend_server(
        reply: impl Fn(&Asked) -> (u16, String) + Send + 'static,
    ) -> (String, AllAsked) {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let asked = AllAsked::default();
        let seen = asked.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                if reader.read_line(&mut first).is_err() {
                    continue;
                }
                let path = first.split_whitespace().nth(1).unwrap_or("").to_string();
                let (mut length, mut bearer) = (0usize, None);
                loop {
                    let mut header = String::new();
                    if reader.read_line(&mut header).unwrap_or(0) == 0 || header.trim().is_empty() {
                        break;
                    }
                    let Some((name, said)) = header.split_once(':') else {
                        continue;
                    };
                    match name.trim().to_ascii_lowercase().as_str() {
                        "content-length" => length = said.trim().parse().unwrap_or(0),
                        "authorization" => {
                            // Whatever stands there, so that a key of nothing is seen as well.
                            let said = said.trim();
                            bearer = Some(
                                said.strip_prefix("Bearer")
                                    .unwrap_or(said)
                                    .trim()
                                    .to_string(),
                            )
                        }
                        _ => {}
                    }
                }
                let mut body = vec![0u8; length];
                if reader.read_exact(&mut body).is_err() {
                    continue;
                }
                let one = Asked {
                    path,
                    bearer,
                    body: serde_json::from_slice(&body).unwrap_or_default(),
                };
                let (status, answer) = reply(&one);
                seen.lock().unwrap().push(one);
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                    answer.len()
                );
            }
        });
        (base, asked)
    }

    /// A house that asks `kind` at `endpoint`, whatever the shell of the test run holds.
    fn asking(kind: ModelKind, endpoint: &str, key: &str) -> RouterConfig {
        RouterConfig {
            kind,
            endpoint: endpoint.into(),
            api_key: key.into(),
            min_confidence: 0.60,
            timeout: Duration::from_secs(5),
            enabled: true,
            ..Default::default()
        }
    }

    fn near(got: f32, wanted: f32) -> bool {
        (got - wanted).abs() < 1e-4
    }

    #[test]
    fn lunaroute_is_asked_with_the_key_and_the_short_policy() {
        let (base, asked) = pretend_server(|one| {
            let p = match one.body["state"].as_str() {
                Some("we're out of coffee") => 0.97,
                Some("the garden looks a mess") => 0.55,
                _ => 0.02,
            };
            (
                200,
                serde_json::json!({"answers": {"house": {"noul": p}}}).to_string(),
            )
        });
        let client = ModelClient::new(asking(ModelKind::LunaRoute, &base, "made-up-key")).unwrap();
        let (respond, sure) = client.classify("we're out of coffee", None).unwrap();
        assert!(respond && near(sure, 0.97), "{respond} {sure}");
        let (respond, sure) = client.classify("good night everyone", None).unwrap();
        assert!(!respond && near(sure, 0.98), "{respond} {sure}");
        assert_eq!(
            client.classify("the garden looks a mess", None),
            None,
            "0.55 is under the bar of 0.60, so the model has no opinion"
        );
        let asked = asked.lock().unwrap();
        assert_eq!(asked.len(), 3);
        assert_eq!(asked[0].path, "/v1/systemone");
        assert_eq!(asked[0].bearer.as_deref(), Some("made-up-key"));
        assert_eq!(asked[0].body["model"], "djev");
        assert_eq!(asked[0].body["state"], "we're out of coffee");
        let question = &asked[0].body["questions"]["house"];
        assert_eq!(question["type"], "noul");
        assert_eq!(question["instructions"], POLICY_LUNAROUTE);
    }

    #[test]
    fn a_lunaroute_that_refuses_or_says_something_else_gives_no_opinion() {
        for (status, answer) in [
            (401, r#"{"error": "bad key"}"#),
            (400, r#"{"error": "systemone_invalid_request"}"#),
            (200, r#"{"answers": {"house": {}}}"#),
            (200, "not json at all"),
        ] {
            let (base, asked) = pretend_server(move |_| (status, answer.to_string()));
            let client =
                ModelClient::new(asking(ModelKind::LunaRoute, &base, "made-up-key")).unwrap();
            assert_eq!(
                client.classify("we're out of coffee", None),
                None,
                "{status} {answer}"
            );
            assert_eq!(asked.lock().unwrap().len(), 1, "asked once, not again");
        }
    }

    #[test]
    fn the_standard_is_asked_with_the_whole_policy_and_what_the_house_knows() {
        let (base, asked) = pretend_server(|one| {
            let message = one.body["messages"][1]["content"].as_str().unwrap_or("");
            let p = if message.contains("boiler") {
                0.91
            } else {
                0.07
            };
            let said = serde_json::json!({"answers": {"house": {"probabilities": {"respond": p, "stay_out": 1.0 - p}}}});
            (
                200,
                serde_json::json!({"choices": [{"message": {"content": said.to_string()}}]})
                    .to_string(),
            )
        });
        let client =
            ModelClient::new(asking(ModelKind::Jev, &base, "a-key-it-has-no-use-for")).unwrap();
        let knows = super::super::ContextBlock {
            roles: Some("ROLES: otto keeps the calendar".into()),
            ..Default::default()
        };
        let (respond, sure) = client
            .classify("the boiler is making a weird noise", Some(&knows))
            .unwrap();
        assert!(respond && near(sure, 0.91), "{respond} {sure}");
        let (respond, sure) = client.classify("my back is killing me", None).unwrap();
        assert!(!respond && near(sure, 0.93), "{respond} {sure}");
        let asked = asked.lock().unwrap();
        assert_eq!(asked[0].path, "/v1/chat/completions");
        assert_eq!(
            asked[0].bearer, None,
            "the standard is on this computer and takes no key"
        );
        let system = asked[0].body["messages"][0]["content"].as_str().unwrap();
        for part in [
            &POLICY[..40],
            &EXAMPLES[..40],
            "ROLES: otto keeps the calendar",
            "stay_out",
        ] {
            assert!(
                system.contains(&part.replace('\n', "\\n")),
                "{part:?} is missing from {system}"
            );
        }
        assert_eq!(
            asked[0].body["messages"][1]["content"],
            r#"{"message":"the boiler is making a weird noise"}"#
        );
    }

    /// The third engine is read twice, with its two choices changing places.
    #[test]
    fn gemma4_is_read_twice_and_a_model_that_only_likes_a_letter_gives_no_opinion() {
        let lettered = |one: &Asked, ask_is: f64| {
            let prompt = one.body["messages"][0]["content"].as_str().unwrap_or("");
            let a_is_ask = prompt.contains("A) it is addressed to the household's assistants");
            let p_a = if a_is_ask { ask_is } else { 1.0 - ask_is };
            serde_json::json!({"choices": [{"logprobs": {"content": [{"top_logprobs": [
                {"token": "A", "logprob": p_a.ln()},
                {"token": " B", "logprob": (1.0 - p_a).ln()},
                {"token": "C", "logprob": -20.0},
            ]}]}}]})
            .to_string()
        };
        let (base, asked) = pretend_server(move |one| (200, lettered(one, 0.9)));
        let client = ModelClient::new(asking(ModelKind::Gemma4, &base, "")).unwrap();
        let (respond, sure) = client.classify("anything fun for tonight?", None).unwrap();
        assert!(respond && near(sure, 0.9), "{respond} {sure}");
        {
            let asked = asked.lock().unwrap();
            assert_eq!(asked.len(), 2, "one read each way round");
            assert_eq!(asked[0].path, "/v1/chat/completions");
            assert_eq!(asked[0].body["model"], "gemma");
            assert_eq!(
                asked[0].body["guided_choice"],
                serde_json::json!(["A", "B"])
            );
            assert_ne!(asked[0].body["messages"], asked[1].body["messages"]);
        }
        // It says A whatever A stands for: the two reads cancel out.
        let (base, _) = pretend_server(|_| {
            (
                200,
                serde_json::json!({"choices": [{"logprobs": {"content": [{"top_logprobs": [
                    {"token": "A", "logprob": 0.95f64.ln()}, {"token": "B", "logprob": 0.05f64.ln()},
                ]}]}}]})
                .to_string(),
            )
        });
        let client = ModelClient::new(asking(ModelKind::Gemma4, &base, "")).unwrap();
        assert_eq!(client.classify("anything fun for tonight?", None), None);
        // And one that names neither letter says nothing.
        let (base, _) = pretend_server(|_| {
            (
                200,
                r#"{"choices": [{"logprobs": {"content": [{"top_logprobs": [{"token": "Yes", "logprob": -0.1}]}]}}]}"#.to_string(),
            )
        });
        let client = ModelClient::new(asking(ModelKind::Gemma4, &base, "")).unwrap();
        assert_eq!(client.classify("anything fun for tonight?", None), None);
    }

    /// A house that asks a chat-completions server at `endpoint` for `some/model`.
    fn chatting(endpoint: &str, key: &str) -> RouterConfig {
        RouterConfig {
            model: "some/model".into(),
            ..asking(ModelKind::Chat, endpoint, key)
        }
    }

    /// What a chat model was asked, and the message of the family's that it was asked about.
    fn asked_about(one: &Asked) -> (&str, &str) {
        let question = one.body["messages"][0]["content"].as_str().unwrap_or("");
        let message = question
            .split_once("<<<\n")
            .and_then(|(_, rest)| rest.split_once("\n>>>"))
            .map_or("", |(message, _)| message);
        (question, message)
    }

    /// The letter that stands for ASK (or for STAY_OUT) in what a chat model was asked.
    fn letter_for(one: &Asked, ask: bool) -> &'static str {
        let a_is_ask = asked_about(one).0.contains("\nA) ASK");
        if a_is_ask == ask { "A" } else { "B" }
    }

    /// A chat model's answer, as such a server wraps it.
    fn writes(text: &str) -> (u16, String) {
        let choice = serde_json::json!({"message": {"role": "assistant", "content": text}, "finish_reason": "stop"});
        (200, serde_json::json!({"choices": [choice]}).to_string())
    }

    /// A chat model that knows its job: the house has something to do about coffee and about bins.
    fn knows_its_job(one: &Asked) -> (u16, String) {
        let ours = ["coffee", "bins", "boiler"]
            .iter()
            .any(|word| asked_about(one).1.contains(word));
        writes(letter_for(one, ours))
    }

    #[test]
    fn any_chat_server_is_asked_twice_and_two_same_answers_are_the_answer() {
        let (base, asked) = pretend_server(knows_its_job);
        let client = ModelClient::new(chatting(&base, "made-up-key")).unwrap();
        assert_eq!(
            client.classify("we're out of coffee", None),
            Some((true, 1.0))
        );
        assert_eq!(
            client.classify("good night everyone", None),
            Some((false, 1.0))
        );
        let asked = asked.lock().unwrap();
        assert_eq!(asked.len(), 4, "each message is read twice");
        for one in asked.iter() {
            assert_eq!(one.path, "/v1/chat/completions");
            assert_eq!(one.bearer.as_deref(), Some("made-up-key"));
            assert_eq!(one.body["model"], "some/model");
            assert_eq!(one.body["temperature"], 0);
            assert_eq!(one.body["max_tokens"], 16);
            assert!(
                one.body.get("logprobs").is_none(),
                "not every server takes that"
            );
            let messages = one.body["messages"].as_array().unwrap();
            assert_eq!(
                messages.len(),
                1,
                "one message, because not every model takes a system one"
            );
            assert_eq!(messages[0]["role"], "user");
        }
        let (first, message) = asked_about(&asked[0]);
        let (second, _) = asked_about(&asked[1]);
        assert_eq!(message, "we're out of coffee");
        assert!(
            first.starts_with(POLICY) && first.contains(EXAMPLES),
            "the whole briefing"
        );
        assert!(
            first.contains("\nA) ASK") && first.contains("\nB) STAY_OUT"),
            "{first}"
        );
        assert!(
            second.contains("\nA) STAY_OUT") && second.contains("\nB) ASK"),
            "{second}"
        );
        assert!(first.ends_with("Answer with the single letter A or B, and nothing else."));
    }

    #[test]
    fn a_chat_server_on_this_computer_is_sent_no_key_and_reads_the_house_before_the_message() {
        let (base, asked) = pretend_server(knows_its_job);
        let client = ModelClient::new(RouterConfig {
            context: Some(true),
            ..chatting(&base, "")
        })
        .unwrap();
        let knows = super::super::ContextBlock {
            roles: Some("ROLES: otto keeps the calendar".into()),
            clock: Some("NOW: saturday evening".into()),
            ..Default::default()
        };
        assert_eq!(
            client.classify("the boiler is making a weird noise", Some(&knows)),
            Some((true, 1.0))
        );
        let asked = asked.lock().unwrap();
        assert_eq!(asked[0].bearer, None);
        let (question, _) = asked_about(&asked[0]);
        let (roles, clock, message) = (
            question.find("ROLES: otto keeps the calendar").unwrap(),
            question.find("NOW: saturday evening").unwrap(),
            question.find("<<<\nthe boiler is making").unwrap(),
        );
        assert!(
            roles < clock && clock < message,
            "what changes least comes first"
        );
    }

    /// The reason for the two reads: a model that likes a letter says that letter both times.
    #[test]
    fn a_chat_model_that_only_likes_a_letter_gives_no_opinion() {
        for letter in ["A", "B"] {
            let (base, asked) = pretend_server(move |_| writes(letter));
            let client = ModelClient::new(chatting(&base, "")).unwrap();
            assert_eq!(client.hear("we're out of coffee", None), Heard::Torn);
            assert_eq!(client.classify("we're out of coffee", None), None);
            assert_eq!(asked.lock().unwrap().len(), 4);
        }
    }

    #[test]
    fn what_a_chat_model_writes_around_its_letter_is_read_past() {
        for (said, letter) in [
            ("A", Some('A')),
            ("b", Some('B')),
            (" B\n", Some('B')),
            ("**A**", Some('A')),
            ("A) ASK — the house has something to do", Some('A')),
            ("B) STAY_OUT — the house stays out of it", Some('B')),
            ("The answer is B.", Some('B')),
            ("Answer: A) ASK", Some('A')),
            (
                "<think>Is it A? Or B? A request, so…</think>\n\nB",
                Some('B'),
            ),
            // Both, or neither, or a thought that never ended: no answer, and no guessing.
            ("A or B", None),
            ("A request like this means B", None),
            ("ASK", None),
            ("a request for the house", None),
            ("", None),
            ("<think>Let me see whether it is A", None),
        ] {
            assert_eq!(letter_in(said), letter, "{said:?}");
        }
    }

    /// A server that says how likely each letter was is believed as far as it is sure.
    #[test]
    fn a_chat_server_that_weighs_its_letters_is_believed_as_far_as_it_is_sure() {
        let weighing = |how_sure: [f64; 2]| {
            move |one: &Asked| {
                if one.body["logprobs"] != true || one.body["top_logprobs"] != 5 {
                    return (400, r#"{"error": "this test wants logprobs"}"#.to_string());
                }
                let ask_first = asked_about(one).0.contains("\nA) ASK");
                let p = how_sure[if ask_first { 0 } else { 1 }];
                let (right, wrong) = (letter_for(one, true), letter_for(one, false));
                let top = serde_json::json!([
                    {"token": right, "logprob": (p * 0.75).ln()},
                    {"token": format!(" {right}"), "logprob": (p * 0.25).ln()},
                    {"token": wrong, "logprob": (1.0 - p).ln()},
                    {"token": "The", "logprob": -9.0},
                ]);
                let choice = serde_json::json!({
                    "message": {"content": right}, "logprobs": {"content": [{"top_logprobs": top}]},
                });
                (200, serde_json::json!({"choices": [choice]}).to_string())
            }
        };
        let weighed = RouterConfig {
            logprobs: true,
            ..chatting("", "")
        };
        let (base, _) = pretend_server(weighing([0.9, 0.7]));
        let client = ModelClient::new(RouterConfig {
            endpoint: base,
            ..weighed.clone()
        })
        .unwrap();
        let (respond, sure) = client.classify("we're out of coffee", None).unwrap();
        assert!(
            respond && near(sure, 0.8),
            "the mean of the two reads: {sure}"
        );

        // The letter it wrote is ASK both times, but it was hardly more likely than the other.
        let (base, _) = pretend_server(weighing([0.58, 0.56]));
        let client = ModelClient::new(RouterConfig {
            endpoint: base,
            ..weighed.clone()
        })
        .unwrap();
        assert!(
            matches!(client.hear("we're out of coffee", None), Heard::Likely(p) if near(p, 0.57))
        );
        assert_eq!(
            client.classify("we're out of coffee", None),
            None,
            "under the bar of 0.60"
        );

        // A server that is asked to weigh and only writes is read by its letter.
        let (base, _) = pretend_server(knows_its_job);
        let client = ModelClient::new(RouterConfig {
            endpoint: base,
            ..weighed
        })
        .unwrap();
        assert_eq!(
            client.classify("we're out of coffee", None),
            Some((true, 1.0))
        );
    }

    #[test]
    fn a_chat_server_that_refuses_the_limits_is_asked_again_with_the_question_alone() {
        // One refuses them outright; the other thinks aloud first, runs into them and says nothing.
        let refuses = |one: &Asked| match one.body.get("max_tokens") {
            Some(_) => (
                400,
                r#"{"error": {"message": "Unsupported parameter: 'max_tokens'"}}"#.to_string(),
            ),
            None => knows_its_job(one),
        };
        let runs_out = |one: &Asked| match one.body.get("max_tokens") {
            Some(_) => (
                200,
                r#"{"choices": [{"message": {"content": ""}, "finish_reason": "length"}]}"#
                    .to_string(),
            ),
            None => knows_its_job(one),
        };
        for server in [
            Box::new(refuses) as Box<dyn Fn(&Asked) -> (u16, String) + Send>,
            Box::new(runs_out),
        ] {
            let (base, asked) = pretend_server(server);
            let client = ModelClient::new(chatting(&base, "")).unwrap();
            assert_eq!(
                client.classify("we're out of coffee", None),
                Some((true, 1.0))
            );
            let asked = asked.lock().unwrap();
            assert_eq!(asked.len(), 4, "each read is asked for twice");
            for again in [&asked[1], &asked[3]] {
                let said: Vec<_> = again.body.as_object().unwrap().keys().collect();
                assert_eq!(said, ["messages", "model"], "nothing but the question");
            }
        }
        // And one that doesn't give a letter the second time either has said nothing.
        let (base, asked) = pretend_server(|_| writes("I would rather not say."));
        let client = ModelClient::new(chatting(&base, "")).unwrap();
        assert_eq!(
            client.hear("we're out of coffee", None),
            Heard::Nothing("its answer can't be read (its answer is neither A nor B)".into())
        );
        assert_eq!(
            asked.lock().unwrap().len(),
            2,
            "and the second read is not made"
        );
    }

    #[test]
    fn why_a_model_says_nothing_is_told_without_the_key() {
        let refusing = |status: u16, answer: &'static str| {
            let (base, asked) = pretend_server(move |_| (status, answer.to_string()));
            let client = ModelClient::new(chatting(&base, "made-up-key")).unwrap();
            let heard = client.hear("we're out of coffee", None);
            assert_eq!(
                asked.lock().unwrap().len(),
                1,
                "{status}: no use in asking again"
            );
            assert_eq!(client.classify("we're out of coffee", None), None);
            heard
        };
        assert_eq!(
            refusing(
                401,
                r#"{"error": {"message": "Incorrect API key provided: made-up-key"}}"#
            ),
            Heard::Nothing("it refuses the house's key (HTTP 401)".into())
        );
        assert_eq!(
            refusing(
                404,
                r#"{"error": {"message": "model 'some/model'\n not found"}}"#
            ),
            Heard::Nothing(
                "it knows no such address or model (HTTP 404): \"model 'some/model' not found\""
                    .into()
            )
        );
        assert_eq!(
            refusing(429, r#"{"error": "out of credit for made-up-key"}"#),
            Heard::Nothing(
                "it takes no more questions for now (HTTP 429): \"out of credit for …\"".into()
            )
        );
        assert_eq!(
            refusing(503, "<html>down for a while</html>"),
            Heard::Nothing("it has trouble of its own (HTTP 503)".into())
        );
        assert_eq!(
            refusing(200, "<html>a page, not a model</html>"),
            Heard::Nothing("its answer can't be read (it is not JSON)".into())
        );
        // Nobody listens at this address.
        let client = ModelClient::new(chatting("http://127.0.0.1:9", "made-up-key")).unwrap();
        assert_eq!(
            client.hear("we're out of coffee", None),
            Heard::Nothing("it could not be reached".into())
        );
        // The same for the engines that were here before: LunaRoute says why, too.
        let (base, _) = pretend_server(|_| (401, r#"{"error": "bad key"}"#.to_string()));
        let client = ModelClient::new(asking(ModelKind::LunaRoute, &base, "made-up-key")).unwrap();
        assert_eq!(
            client.hear("we're out of coffee", None),
            Heard::Nothing("it refuses the house's key (HTTP 401)".into())
        );
    }

    /// A model that wasn't made for it reads what the house knows as reasons to stay out (see
    /// `tells_what_the_house_knows`), so it is told the message alone, wherever it runs.
    #[test]
    fn a_chat_server_is_told_what_the_house_knows_only_when_the_house_says_so() {
        for address in [
            "http://127.0.0.1:11434",
            "http://192.168.1.20:8000/v1",
            "http://mini.local:11434",
            "https://api.openai.com/v1",
            "https://openrouter.ai/api/v1",
        ] {
            assert!(
                !chatting(address, "").tells_what_the_house_knows(),
                "{address}"
            );
            for said in [true, false] {
                let says = RouterConfig {
                    context: Some(said),
                    ..chatting(address, "")
                };
                assert_eq!(
                    says.tells_what_the_house_knows(),
                    said,
                    "the house's word counts"
                );
            }
        }
        let knows = super::super::ContextBlock {
            roles: Some("ROLES: otto keeps the calendar".into()),
            plan: Some("PLAN: monday pasta".into()),
            ..Default::default()
        };
        let question_with = |context: Option<bool>| {
            let (base, asked) = pretend_server(knows_its_job);
            let client = ModelClient::new(RouterConfig {
                context,
                ..chatting(&base, "")
            })
            .unwrap();
            client
                .classify("the bins go out tonight", Some(&knows))
                .unwrap();
            let asked = asked.lock().unwrap();
            asked_about(&asked[0]).0.to_string()
        };
        for untold in [question_with(None), question_with(Some(false))] {
            assert!(
                !untold.contains("ROLES") && !untold.contains("PLAN"),
                "{untold}"
            );
            assert!(
                untold.starts_with(POLICY) && untold.contains("<<<\nthe bins go out tonight\n>>>")
            );
        }
        let told = question_with(Some(true));
        assert!(
            told.contains("ROLES: otto") && told.contains("PLAN: monday pasta"),
            "{told}"
        );
        let c = RouterConfig::from_toml("[router]\nstrategy = \"chat\"\ncontext = true\n");
        assert_eq!(c.context, Some(true));
        assert_eq!(
            RouterConfig::from_toml("[router]\ncontext = no\n").context,
            Some(false)
        );
        assert_eq!(
            RouterConfig::from_toml("[router]\nstrategy = \"chat\"\n").context,
            None
        );
    }

    #[test]
    fn a_chat_server_is_found_however_its_address_is_written() {
        for (written, asked_at) in [
            (
                "http://127.0.0.1:11434",
                "http://127.0.0.1:11434/v1/chat/completions",
            ),
            (
                "http://127.0.0.1:11434/",
                "http://127.0.0.1:11434/v1/chat/completions",
            ),
            (
                "https://api.openai.com/v1",
                "https://api.openai.com/v1/chat/completions",
            ),
            (
                "https://openrouter.ai/api/v1/",
                "https://openrouter.ai/api/v1/chat/completions",
            ),
            (
                "https://generativelanguage.googleapis.com/v1beta/openai",
                "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions",
            ),
            (
                "https://x.example/openai/deployments/d/chat/completions?api-version=1",
                "https://x.example/openai/deployments/d/chat/completions?api-version=1",
            ),
            ("localhost:8000", "localhost:8000/v1/chat/completions"),
        ] {
            assert_eq!(chat_address(written), asked_at);
        }
    }

    #[test]
    fn a_house_names_any_chat_server_and_its_model() {
        let c = RouterConfig::from_toml(
            "[router]\nstrategy = \"chat\"\nendpoint = \"http://127.0.0.1:11434\"\nmodel = \"qwen2.5:7b\"   # any model it has\nlogprobs = true\napi_key = \"\"\n",
        );
        assert_eq!(c.kind, ModelKind::Chat);
        assert_eq!(c.model, "qwen2.5:7b");
        assert!(c.logprobs && c.enabled);
        assert_eq!((c.api_key.as_str(), c.key_from_shell), ("", false));
        assert_eq!(c.lacks(), None, "a server on this computer needs no key");
        assert!(ModelClient::new(c).is_some());
        for named in ["openai", "OpenAI-compatible", "Chat"] {
            let c = RouterConfig::from_toml(&format!("[router]\nstrategy = \"{named}\"\n"));
            assert_eq!(c.kind, ModelKind::Chat, "{named}");
            assert!(
                !c.logprobs,
                "nobody is asked to weigh unless the house says so"
            );
            // Which of a server's models is meant, nobody can guess: so it isn't asked.
            assert_eq!(c.lacks(), Some(Lacking::Model));
            assert!(c.enabled && ModelClient::new(c).is_none());
        }
        // The other engines are one model each.
        let luna = RouterConfig::from_toml("[router]\nstrategy = \"lunaroute\"\napi_key = \"\"\n");
        assert_eq!(luna.lacks(), Some(Lacking::Key));
        assert_eq!(
            RouterConfig::from_toml("[router]\nstrategy = \"jev\"\n").lacks(),
            None
        );
        // A name nobody knows is kept, to be told; `pattern` is known, and what is off is off.
        let unknown = |text: &str| RouterConfig::from_toml(text).unknown_strategy;
        assert_eq!(
            unknown("[router]\nstrategy = \"lunarout\"\n").as_deref(),
            Some("lunarout")
        );
        assert_eq!(unknown("[router]\nstrategy = \"Pattern\"\n"), None);
        assert_eq!(
            unknown("[router]\nenabled = false\nstrategy = \"lunarout\"\n"),
            None
        );
        assert_eq!(
            unknown("[router]\nstrategy = \"lunarout\"\nstrategy = \"chat\"\n"),
            None
        );
    }

    /// The whole of it: where the wording is silent a chat server is asked, and the house answers.
    #[test]
    fn where_the_ladder_is_silent_a_chat_server_can_have_the_house_answer() {
        let (c, o) = (cfg(), om());
        let (base, asked) = pretend_server(knows_its_job);
        let hybrid = HybridStrategy::new(chatting(&base, ""));
        let r = req("the boiler is making a weird noise at night", &c, &o);
        assert!(matches!(
            PatternStrategy.decide(&r).unwrap().election,
            Election::Silence(_)
        ));
        let out = hybrid.decide(&r).unwrap();
        assert_eq!((out.decided_by, out.confidence), ("model", Some(1.0)));
        assert!(
            matches!(&out.election, Election::One { bot, addressed_by: AddressedBy::Concierge, .. } if bot.bot_id == "otto"),
            "the one who speaks for the house answers"
        );
        // It would stay out of this one, so the ladder's silence stands; and the ladder's own
        // answers are never put to it.
        let stays = hybrid
            .decide(&req("my back is killing me", &c, &o))
            .unwrap();
        assert!(matches!(stays.election, Election::Silence(_)));
        assert_eq!(stays.decided_by, "pattern");
        let before = asked.lock().unwrap().len();
        hybrid
            .decide(&req("add milk to the shopping list", &c, &o))
            .unwrap();
        assert_eq!(asked.lock().unwrap().len(), before);
    }

    /// And WHO of the house: the model says whether, never who. Where it lets the house in, the
    /// helper who answers is the one who answers where the wording alone says the house is
    /// meant. "can you tell me what's for dinner?" is left to two people by its wording, and
    /// the concierge answered it where a model let the house in, while "what's for dinner?"
    /// was the kitchen's; and so with every other topic that a helper has.
    #[test]
    fn what_a_model_lets_the_house_say_is_said_by_whoever_has_the_topic() {
        use crate::notify::ownership::Domain;
        let c = cfg();
        let with_a_cook = OwnerMap::from_pairs([
            ("nora", vec!["meals", "nutrition"]),
            ("bruno", vec!["cooking", "recipes"]),
            ("mira", vec!["workouts"]),
            ("otto", vec!["calendar", "coordination", "shopping"]),
        ]);
        let (base, asked) = pretend_server(|one| writes(letter_for(one, true)));
        let hybrid = HybridStrategy::new(chatting(&base, ""));
        let voice = |text: &str, o: &OwnerMap| {
            let r = req(text, &c, o);
            assert!(
                matches!(
                    PatternStrategy.decide(&r).unwrap().election,
                    Election::Silence(_)
                ),
                "{text:?}: its wording leaves it to the two people"
            );
            let out = hybrid.decide(&r).unwrap();
            assert_eq!(out.decided_by, "model", "{text:?}");
            match out.election {
                Election::One {
                    bot, addressed_by, ..
                } => (bot.bot_id, addressed_by),
                _ => panic!("{text:?}: the model let the house in, and nobody answers"),
            }
        };
        let kitchen = ("bruno".to_string(), AddressedBy::MealRead);
        let house = ("otto".to_string(), AddressedBy::Concierge);
        for read in [
            "can you tell me what's for dinner?",
            "do you know what’s for dinner tomorrow?",
        ] {
            assert_eq!(voice(read, &with_a_cook), kitchen, "{read:?}");
        }
        // What decides about a meal is for whoever plans the meals, and a workout for whoever
        // has the training: as where the wording says the house is meant.
        assert_eq!(
            voice("can you suggest a dinner for Thursday?", &with_a_cook),
            (
                "nora".to_string(),
                AddressedBy::Domain(Domain::MealPlanning)
            )
        );
        assert_eq!(
            voice("can you move my workout to Friday?", &with_a_cook),
            ("mira".to_string(), AddressedBy::Domain(Domain::Workouts))
        );
        // What nobody has is the concierge's, and so is what the concierge has.
        for other in [
            "do you know why the boiler is so loud?",
            "can you put the dentist on the calendar?",
        ] {
            assert_eq!(voice(other, &with_a_cook), house, "{other:?}");
        }
        // Whoever has the kitchen: in a house where the one who plans the meals cooks too, she
        // does. Where the one who speaks for the house cooks, the kitchen has no voice of its
        // own, and a meal goes to whoever has the meals, as it does by the wording.
        let read = "can you tell me what's for dinner?";
        assert_eq!(
            voice(read, &om()),
            ("nora".to_string(), AddressedBy::MealRead)
        );
        let the_house_cooks = OwnerMap::from_pairs([
            ("nora", vec!["nutrition"]),
            ("otto", vec!["cooking", "meals", "coordination"]),
        ]);
        assert_eq!(
            voice(read, &the_house_cooks),
            (
                "nora".to_string(),
                AddressedBy::Domain(Domain::MealPlanning)
            )
        );
        // The rule itself, for every line above and each of the three houses: whoever answers
        // where a model let the house in is whoever answers the same line written by somebody
        // who is alone with the house, where the wording decides and no model is asked.
        let alone = |text: &str, o: &OwnerMap| {
            let mut r = req(text, &c, o);
            r.human_count = 1;
            match PatternStrategy.decide(&r).unwrap().election {
                Election::One {
                    bot, addressed_by, ..
                } => (bot.bot_id, addressed_by),
                _ => panic!("{text:?}: written by somebody alone with the house, nobody answers"),
            }
        };
        for o in [&with_a_cook, &om(), &the_house_cooks] {
            for line in [
                "can you tell me what's for dinner?",
                "do you know what’s for dinner tomorrow?",
                "can you suggest a dinner for Thursday?",
                "can you move my workout to Friday?",
                "do you know why the boiler is so loud?",
                "can you put the dentist on the calendar?",
            ] {
                assert_eq!(voice(line, o), alone(line, o), "{line:?}");
            }
        }
        assert!(!asked.lock().unwrap().is_empty(), "the model was asked");
    }

    /// The house listens to Telegram on an async runtime and asks from there, for every kind of
    /// model. The client that waits for the answer panics on such a thread in a debug build.
    #[test]
    fn the_model_can_be_asked_from_where_the_house_listens() {
        let (c, o) = (cfg(), om());
        let (base, _) = pretend_server(knows_its_job);
        let (luna, _) =
            pretend_server(|_| (200, r#"{"answers": {"house": {"noul": 0.97}}}"#.to_string()));
        let listening = tokio::runtime::Runtime::new().unwrap();
        let decided_by = listening.block_on(async {
            [
                chatting(&base, ""),
                asking(ModelKind::LunaRoute, &luna, "made-up-key"),
            ]
            .map(|asks| {
                let r = req("the boiler is making a weird noise at night", &c, &o);
                HybridStrategy::new(asks).decide(&r).unwrap().decided_by
            })
        });
        assert_eq!(decided_by, ["model", "model"]);
    }

    /// A house folder with these settings and nothing else.
    fn house_with(settings: &str) -> tempfile::TempDir {
        let house = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(house.path().join(".wg")).unwrap();
        std::fs::write(house.path().join(".wg").join("config.toml"), settings).unwrap();
        house
    }

    fn chat_house(base: &str, more: &str) -> tempfile::TempDir {
        house_with(&format!(
            "[agent]\nmodel = \"not-this-one\"\n\n[router]\nstrategy = \"chat\"\nendpoint = \"{base}\"\nmodel = \"some/model\"\napi_key = \"made-up-key\"\n{more}"
        ))
    }

    #[test]
    fn trying_the_router_says_that_its_model_answers() {
        let (base, asked) = pretend_server(knows_its_job);
        let house = chat_house(&base, "");
        assert_eq!(
            try_router(house.path(), None).unwrap(),
            format!(
                "the model some/model at {base} is asked where the wording of a message doesn't say who is meant, and it answers."
            )
        );
        let asked = asked.lock().unwrap();
        assert_eq!(asked.len(), 2 * PLAIN.len());
        let plain: Vec<_> = asked
            .iter()
            .step_by(2)
            .map(|one| asked_about(one).1)
            .collect();
        assert_eq!(
            plain,
            PLAIN.map(|(plain, _)| plain),
            "made-up sentences, and nothing else"
        );
    }

    #[test]
    fn trying_the_router_with_a_message_says_what_its_model_makes_of_it() {
        let (base, _) = pretend_server(knows_its_job);
        let house = chat_house(&base, "");
        let who = format!("the model some/model at {base}");
        assert_eq!(
            try_router(house.path(), Some("the bins go out tonight")).unwrap(),
            format!("{who} would have the house answer that (1.00).")
        );
        assert_eq!(
            try_router(house.path(), Some("tell us a joke")).unwrap(),
            format!("{who} would have the house stay out of that (1.00).")
        );
        let (base, _) = pretend_server(|_| writes("A"));
        let house = chat_house(&base, "");
        assert_eq!(
            try_router(house.path(), Some("tell us a joke")).unwrap(),
            format!(
                "the model some/model at {base} says one thing about that and then the other, so the wording decides."
            )
        );
    }

    #[test]
    fn trying_the_router_says_why_its_model_is_no_help() {
        let failed =
            |house: &tempfile::TempDir| try_router(house.path(), None).unwrap_err().to_string();
        // It doesn't answer.
        let (base, asked) = pretend_server(|_| (401, r#"{"error": "no"}"#.to_string()));
        assert_eq!(
            failed(&chat_house(&base, "")),
            format!(
                "the model some/model at {base} doesn't answer: it refuses the house's key (HTTP 401). So the wording of a message alone decides whether the house is meant (docs/48)."
            )
        );
        assert_eq!(asked.lock().unwrap().len(), 1, "one refusal is enough");
        // It answers everything.
        let (base, _) = pretend_server(|one| writes(letter_for(one, true)));
        assert_eq!(
            failed(&chat_house(&base, "")),
            format!(
                "the model some/model at {base} answers, but it would answer \"good night everyone\" and answer \"work has been mad lately\". So it is no help in telling who is meant (docs/48)."
            )
        );
        // One answer where nobody asked is enough.
        let (base, _) = pretend_server(|one| match asked_about(one).1.contains("good night") {
            true => writes(letter_for(one, true)),
            false => knows_its_job(one),
        });
        assert_eq!(
            failed(&chat_house(&base, "")),
            format!(
                "the model some/model at {base} answers, but it would answer \"good night everyone\". So it is no help in telling who is meant (docs/48)."
            )
        );
        // It stays out of everything.
        let (base, _) = pretend_server(|one| writes(letter_for(one, false)));
        assert!(failed(&chat_house(&base, "")).contains(
            "answers, but it would stay out of \"we're out of coffee\" and stay out of \"can someone remind me about the bins tomorrow\". So it is no help"
        ));
        // It never has the house answer: it would leave one plain request and can't say about the
        // other.
        let (base, _) = pretend_server(|one| match asked_about(one).1 {
            message if message.contains("coffee") => writes(letter_for(one, false)),
            message if message.contains("bins") => writes("A"),
            _ => knows_its_job(one),
        });
        assert_eq!(
            failed(&chat_house(&base, "")),
            format!(
                "the model some/model at {base} answers, but it would stay out of \"we're out of coffee\", and it is not sure about 1 of 4 plain sentences. So it is no help in telling who is meant (docs/48)."
            )
        );
        // It can't say about either request, and it is right about the rest.
        let (base, _) = pretend_server(|one| {
            match ["coffee", "bins"]
                .iter()
                .any(|w| asked_about(one).1.contains(w))
            {
                true => writes("A"),
                false => knows_its_job(one),
            }
        });
        assert_eq!(
            failed(&chat_house(&base, "")),
            format!(
                "the model some/model at {base} answers, but it is not sure about 2 of 4 plain sentences, and every request is among them. So it is no help in telling who is meant (docs/48)."
            )
        );
        // It likes a letter.
        let (base, _) = pretend_server(|_| writes("B"));
        assert!(failed(&chat_house(&base, "")).ends_with(
            "answers, but it is sure about none of 4 plain sentences, so the wording of a message decides anyway (docs/48)."
        ));
        // The house doesn't say enough, or says a name nobody knows.
        assert_eq!(
            failed(&house_with(
                "[router]\nstrategy = \"chat\"\nendpoint = \"http://127.0.0.1:9\"\n"
            )),
            "the house is set to ask a model at http://127.0.0.1:9 where the wording of a message doesn't say, but doesn't name the model, so it never asks. Put model = \"…\" under [router] in .wg/config.toml (docs/48)."
        );
        assert_eq!(
            failed(&house_with(
                "[router]\nstrategy = \"lunaroute\"\napi_key = \"\"\n"
            )),
            "the house is set to ask LunaRoute where the wording of a message doesn't say, but has no key for it, so it never asks. Put api_key = \"…\" under [router] in .wg/config.toml (docs/48)."
        );
        assert_eq!(
            failed(&house_with("[router]\nstrategy = \"lunarout\"\n")),
            "[router] in .wg/config.toml names the strategy \"lunarout\", which nobody knows, so no model is asked (docs/48)."
        );
        assert_eq!(
            failed(&house_with(
                "[router]\nstrategy = \"lunaroute\"\nendpoint = \"http://127.0.0.1:9\"\napi_key = \"made-up-key\"\n"
            )),
            "lunaroute at http://127.0.0.1:9 doesn't answer: it could not be reached. So the wording of a message alone decides whether the house is meant (docs/48)."
        );
    }

    #[test]
    fn trying_the_router_of_a_house_that_asks_no_model_says_so() {
        let nobody = "no model is asked who is meant: the wording of a message decides alone.";
        for settings in [
            "[agent]\nmodel = \"x\"\n",
            "[router]\nstrategy = \"pattern\"\n",
            "[router]\nstrategy = \"chat\"\nmodel = \"some/model\"\nenabled = false\n",
        ] {
            let house = house_with(settings);
            assert_eq!(
                try_router(house.path(), None).unwrap(),
                nobody,
                "{settings}"
            );
            assert_eq!(try_router(house.path(), Some("hello")).unwrap(), nobody);
        }
    }

    /// One plain request that it would leave is less help, and not none: it still has the house
    /// answer where the wording alone would not, and it never has it answer where nobody asked.
    #[test]
    fn a_model_that_would_leave_one_plain_request_is_said_to_be() {
        let leaves_the_bins = |one: &Asked| match asked_about(one).1.contains("bins") {
            true => writes(letter_for(one, false)),
            false => knows_its_job(one),
        };
        let (base, _) = pretend_server(leaves_the_bins);
        assert_eq!(
            try_router(chat_house(&base, "").path(), None).unwrap(),
            format!(
                "the model some/model at {base} is asked where the wording of a message doesn't say who is meant, and it answers, though it would stay out of \"can someone remind me about the bins tomorrow\"."
            )
        );
        // And it can't say about a third sentence.
        let (base, _) =
            pretend_server(move |one| match asked_about(one).1.contains("mad lately") {
                true => writes("B"),
                false => leaves_the_bins(one),
            });
        assert!(try_router(chat_house(&base, "").path(), None).unwrap().ends_with(
            "and it answers, though it would stay out of \"can someone remind me about the bins tomorrow\" and it is not sure about 1 of 4 plain sentences."
        ));
    }

    #[test]
    fn a_model_that_is_not_sure_about_some_plain_sentences_is_said_to_be() {
        // Torn about the bins, right about the rest.
        let (base, _) = pretend_server(|one| match asked_about(one).1.contains("bins") {
            true => writes("A"),
            false => knows_its_job(one),
        });
        let house = chat_house(&base, "");
        assert!(
            try_router(house.path(), None)
                .unwrap()
                .ends_with("and it answers, though it is not sure about 1 of 4 plain sentences.")
        );
    }
}
