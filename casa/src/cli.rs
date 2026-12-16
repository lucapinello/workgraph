//! The Casa commands: everything `wg` does not ship. Stock WG stays untouched.

use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser, Debug)]
#[command(
    name = "casa-wg",
    version,
    about = "Casa's household layer on top of stock WG"
)]
pub struct Cli {
    /// WG directory [default: .wg]
    #[arg(long, global = true)]
    pub dir: Option<PathBuf>,
    /// Output as JSON
    #[arg(long, global = true)]
    pub json: bool,
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Add something for the house to do
    Add {
        title: String,
        #[arg(long)]
        id: Option<String>,
        /// What exactly is wanted
        #[arg(long, short, default_value = "")]
        details: String,
        /// Wait until these tasks are done
        #[arg(long, value_delimiter = ',')]
        after: Vec<String>,
        #[arg(long, short)]
        tag: Vec<String>,
        /// The helper or person it is for, by name
        #[arg(long)]
        assign: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        timeout: Option<String>,
        /// Ask with "Looks good" and "Change something" buttons
        #[arg(long)]
        confirm: bool,
        /// Ask with this button: KEY=Label, or just a label
        #[arg(long)]
        choice: Vec<String>,
        /// Leave it as a draft; `wg publish <id> --only` starts it
        #[arg(long)]
        hold: bool,
    },
    /// The house's regular jobs, and how each one is doing
    Jobs {
        #[command(flatten)]
        jobs: JobsFile,
        #[command(subcommand)]
        command: Option<JobsCommands>,
    },
    /// Keep the house running: WG, the regular jobs, and work that had to wait for Claude
    Keeper {
        #[command(subcommand)]
        command: KeeperCommands,
    },
    /// Start or stop the WG service of this house
    Engine {
        #[command(subcommand)]
        command: EngineCommands,
    },
    /// Start an AI helper in this house (WG calls this; see .wg/executors/claude.toml)
    Helper {
        /// The Claude program and its arguments
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        claude: Vec<String>,
    },
    /// The chat sessions and the helper each one belongs to
    Sessions,
    /// Write to the person who looks after the house, in private
    TellOwner { text: String },
    /// The family's Telegram conversation, reminders, digest and week views
    Telegram {
        #[command(subcommand)]
        command: TelegramCommands,
    },
    /// Ask how dinner was, and record what comes back
    Feedback {
        #[command(subcommand)]
        command: FeedbackCommands,
    },
}

/// A path as it was meant where the command was typed. The command itself runs in the house folder.
fn from_here(path: &str) -> std::io::Result<PathBuf> {
    std::path::absolute(path)
}

#[derive(clap::Args, Debug)]
pub struct JobsFile {
    /// The list of jobs [default: $CASA_JOBS, or jobs.toml in the house folder]
    #[arg(long, value_parser = from_here)]
    pub file: Option<PathBuf>,
}

#[derive(Subcommand, Debug)]
pub enum JobsCommands {
    /// Do a job now
    Run {
        id: String,
    },
    /// Hold a job until `resume`
    Pause {
        id: String,
    },
    Resume {
        id: String,
    },
    /// Run a job's command inside its task (WG calls this)
    #[command(hide = true)]
    Exec {
        id: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum KeeperCommands {
    /// Start it in the background
    Start {
        #[command(flatten)]
        jobs: JobsFile,
        /// Where it writes what it has to say
        #[arg(long, value_parser = from_here)]
        log: PathBuf,
    },
    Stop,
    /// Run until stopped
    Run(JobsFile),
    /// Run, and start again after a crash
    #[command(hide = true)]
    Watch(JobsFile),
    /// Say how the house is doing; exits 1 when something is wrong
    Status,
}

#[derive(Subcommand, Debug)]
pub enum EngineCommands {
    Start,
    Stop,
    Restart,
}

#[derive(Subcommand, Debug)]
pub enum FeedbackCommands {
    /// Compose the (rate-limited) evening "how was dinner?" ask for tonight's
    /// dish and record that it went out. Prints the family-voice line to stdout.
    Ask {
        /// Override the dish (default: tonight's dinner from the plan).
        #[arg(long)]
        dish: Option<String>,

        /// The date to reason about, YYYY-MM-DD (default: today, local).
        #[arg(long)]
        today: Option<String>,

        /// Send even if the nag gate would suppress it (one-per-day / two-silent).
        #[arg(long)]
        force: bool,

        /// Compose but do not record the ask (no state written).
        #[arg(long)]
        dry_run: bool,

        /// Deliver the composed line to the family group via the configured
        /// Telegram bot — and record the ask only once delivery SUCCEEDED. Without
        /// this flag the command composes and records, and somebody else must send
        /// it: that split is how 54 days of "backing off" happened, because a
        /// recorded ask nobody received makes the family look silent and the gate
        /// goes quiet for good. A failed delivery records NOTHING and exits
        /// non-zero, leaving the gate free to retry. Never sends under --dry-run.
        #[arg(long)]
        send: bool,
    },

    /// Route a family reply/reaction into a rating and append it to
    /// `plans/feedback.jsonl`. A reply with no clear sentiment is not recorded.
    Record {
        /// Who reacted (the human's display handle).
        #[arg(long)]
        rater: String,

        /// The reply text or emoji reaction (e.g. "👍", "loved it", "too bland").
        #[arg(long)]
        reply: String,

        /// Override the dish this rates (default: tonight's dinner from the plan).
        #[arg(long)]
        dish: Option<String>,

        /// The date to reason about, YYYY-MM-DD (default: today, local).
        #[arg(long)]
        today: Option<String>,
    },

    /// Print the ratings digest: the plan briefing by default, or the personas'
    /// session one-liner with `--session`.
    Summary {
        /// Print the warm one-liner for session summaries instead of the briefing.
        #[arg(long)]
        session: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum TelegramCommands {
    /// Start the Telegram bot listener
    ///
    /// Polls the Telegram Bot API for messages and dispatches WG
    /// commands like: claim, done, fail, input, status, ready, help
    Listen {
        /// Telegram chat ID to listen in (uses configured chat_id if not specified)
        #[arg(long)]
        chat_id: Option<String>,
    },

    /// Send a message to the configured Telegram chat
    Send {
        /// Message to send
        message: String,

        /// Target chat ID (uses configured chat_id if not specified)
        #[arg(long)]
        chat_id: Option<String>,

        /// Send AS this composing persona (bot id or agent_id, e.g. `otto`).
        /// When nobody is named, it comes from the one who speaks for the house.
        /// The message leaves via that persona's bot; if the persona has no
        /// configured bot the send HARD-FAILS instead of silently falling back
        /// to another bot. Every non-conversation outbound (review digest,
        /// reminders, standup, plan announcements) that is signed as a voice
        /// MUST name that voice here so it never delivers under the wrong
        /// identity (task `review-digest-sent`).
        #[arg(long, visible_alias = "as")]
        persona: Option<String>,

        /// Resolve and print the target bot + chat + API URL (token redacted)
        /// WITHOUT sending. Credential-free way to verify send resolution —
        /// notably that a bots-map-only config picks a real token instead of
        /// the empty-token `bot//sendMessage` 404, and that `--persona` binds
        /// to the right bot.
        #[arg(long = "dry-run")]
        dry_run: bool,
    },

    /// Show Telegram configuration status
    Status,

    /// Report whether the listener is actually HEARING the family.
    ///
    /// Reads the per-bot poll health the running listener publishes under
    /// `.wg/service/listener_health/` and answers the one question the
    /// supervisor cannot answer by checking that a process exists: are inbound
    /// messages arriving? Exits 0 when healthy, **1 when the listener is deaf
    /// or nothing is polling**, so a supervisor can branch on it directly.
    ///
    /// Why this exists (task `investigate-telegram-getupdates`): on 2026-07-24
    /// a network-policy block on `api.telegram.org` made all five bots fail
    /// every poll for over two hours. The listener process was alive, the
    /// supervisor was satisfied, and the family chat was silently deaf — the
    /// only evidence was 889 identical lines in `.casa/telegram.log`.
    Health {
        /// Print nothing; communicate only via the exit code.
        #[arg(long, short)]
        quiet: bool,
    },

    /// Poll for replies from the configured Telegram chat
    ///
    /// Calls the Telegram Bot API getUpdates endpoint and filters for messages
    /// from the configured chat_id. Returns the reply text or empty/timeout.
    Poll {
        /// Maximum time to wait for a reply in seconds (default: 120)
        #[arg(long, default_value = "120")]
        timeout: u64,

        /// Target chat ID (uses configured chat_id if not specified)
        #[arg(long)]
        chat_id: Option<String>,
    },

    /// Send a message and wait for reply
    ///
    /// Sends the message and polls for reply at intervals. Times out after
    /// configurable max wait. Includes task ID context in sent messages.
    Ask {
        /// Message to send and wait for reply to
        message: String,

        /// Maximum time to wait for a reply in seconds (default: 600)
        #[arg(long, default_value = "600")]
        timeout: u64,

        /// Polling interval in seconds (default: 30)
        #[arg(long, default_value = "30")]
        interval: u64,

        /// Target chat ID (uses configured chat_id if not specified)
        #[arg(long)]
        chat_id: Option<String>,

        /// Task ID to include in message context (optional)
        #[arg(long)]
        task_id: Option<String>,
    },

    /// List all configured Telegram bots
    ///
    /// Reads the `[telegram]` section of `notify.toml` and prints every bot:
    /// the legacy single-bot config (if present) plus every entry under
    /// `[telegram.bots.<id>]`, with bot id, agent binding, chat id, and a
    /// truncated token preview. Use this to verify multi-bot setups before
    /// starting `wg telegram listen`.
    ListBots,

    /// Post a family standup: one message per named voice, in roster order
    ///
    /// Walks the current project's ordered `household.toml` `[[agent]]` roster,
    /// joins each id to `[telegram.bots.<id>]`, and posts each persona's
    /// family-voice check-in AS that bot, grounded in its live graph state.
    /// Missing or malformed multi-voice roster configuration fails closed.
    /// This is the on-demand equivalent of typing `/standup` in the group. Use
    /// `--dry-run` to print the posts in roster order without sending.
    Standup {
        /// Group chat ID to post to (defaults to the configured group chat)
        #[arg(long)]
        chat_id: Option<String>,

        /// Print the posts in roster order instead of sending them
        #[arg(long)]
        dry_run: bool,
    },

    /// Show how a group message would be routed to a family voice (diagnostic)
    ///
    /// Runs the exact `route_natural` decision the `wg telegram listen`
    /// listener uses for an inbound group message — resolving @mentions, the
    /// first family name in the text, reply-chains, and the concierge fallback
    /// — and prints which voice it lands on, without sending anything. Use it
    /// to verify natural-group routing (docs/09 §natural-group) end-to-end
    /// against your real `notify.toml` bots, no live group needed.
    Route {
        /// The group message text to route (e.g. "nora, what's for dinner?")
        message: String,

        /// The `@username` of the bot this message replies to, if any
        /// (drives reply-chain routing).
        #[arg(long)]
        reply_to_bot: Option<String>,

        /// Chat kind: group | supergroup | private (defaults to supergroup).
        #[arg(long, default_value = "supergroup")]
        chat_type: String,

        /// The group chat id the message arrived in (the reply target).
        #[arg(long, default_value = "-1000000000001")]
        chat_id: String,
    },

    /// Elect the responder(s) for a group message in all-bots-privacy-off mode
    ///
    /// Runs the exact `elect_responders` decision the `wg telegram listen`
    /// listener uses once a message survives cross-bot dedupe: @mention,
    /// addressed name, reply-chain, collective-address (the configured
    /// household roster answers), team-directed unaddressed ask (the configured
    /// coordination owner answers), else silence. Prints who answers without
    /// sending anything — verify the election table (docs/09 §natural-group)
    /// against your real `household.toml` + `notify.toml`, no live group needed.
    Elect {
        /// The group message text to elect on (e.g. "hey guys, dinner?")
        message: String,

        /// The `@username` of the bot this message replies to, if any.
        #[arg(long)]
        reply_to_bot: Option<String>,

        /// Chat kind: group | supergroup | private (defaults to supergroup).
        #[arg(long, default_value = "supergroup")]
        chat_type: String,

        /// The group chat id the message arrived in (the reply target).
        #[arg(long, default_value = "-1000000000001")]
        chat_id: String,

        /// Override the number of human members in the group. The membership-
        /// aware silence rule answers greetings in a single-human group (1) but
        /// stays silent on small talk once a second human joins (2+). Defaults
        /// to the onboarded-human count read from the project's `agency/`, so
        /// pass `--humans 2` to preview the conservative rule without a second
        /// human actually onboarded.
        #[arg(long)]
        humans: Option<usize>,
    },

    /// Resolve the sender of a raw Telegram update against the binding map
    ///
    /// The Fix #5 diagnostic. Feeds a raw `getUpdates` element through the SAME
    /// boundary path the `wg telegram listen` listener uses — `extract_sender`
    /// (id + username + is_bot) then `find_by_identity` (numeric id first, then
    /// @username) — and prints who it resolved to. Proves a human bound by their
    /// numeric id resolves even with no public @username (the "unrecognized
    /// sender 'unknown'" live failure). Reads bindings from the current
    /// project's `agency/`; nothing is sent.
    ResolveSender {
        /// The raw update JSON, inline or `@path/to/update.json` to read a file.
        update: String,
    },

    /// Register the family command set with Telegram for autocomplete
    ///
    /// Calls `setMyCommands` for EVERY configured bot with the shared set
    /// (`/dinner`, `/shopping`, `/week`, `/reminders`, `/standup`, `/help`), so
    /// the commands autocomplete when a user types `/` in the group or a 1:1.
    /// Every bot registers the full set (any bot can receive a `/command`; the
    /// listener's election decides who answers). Each registration is verified
    /// by reading the menu back with `getMyCommands`; no tokens are logged.
    RegisterCommands,

    /// Compose a family command's reply against live data, without sending
    ///
    /// Renders one command (`dinner`, `shopping`, `week`, `reminders`,
    /// `standup`, `help`) from the real `plans/` + graph and prints it — the
    /// dry-run / scripted-test entry point proving each command returns grounded
    /// content in the owner's voice. Use `--today` to pin the date so the
    /// "current week" / "tonight's dinner" selection is deterministic.
    Command {
        /// The command name, with or without the leading slash (e.g. `dinner`).
        name: String,

        /// Resolve "today" to this date (YYYY-MM-DD) instead of the system
        /// clock, so dinner/week selection is deterministic.
        #[arg(long)]
        today: Option<String>,
    },

    /// Dry-run the conversational composer for a plain (non-command) message
    ///
    /// Exercises the 1:1 / group-name-addressed reply path without a live bot:
    /// prints the route decision (which bot answers, in which chat, how it was
    /// addressed) and the outbound replies it WOULD send. With `--session-reply`
    /// it runs the full persistent-session round-trip against an ephemeral
    /// fixture session. Credential-free — nothing is sent.
    Conversation {
        /// Elected/receiving channel_type: `telegram` or `telegram:<bot_id>`.
        #[arg(long, default_value = "telegram")]
        channel: String,

        /// The chat id to reply in (the 1:1 chat, or the group chat).
        #[arg(long)]
        chat: String,

        /// The Telegram user id of the sender.
        #[arg(long)]
        sender: String,

        /// The message body.
        #[arg(long)]
        message: String,

        /// Treat this as a group-elected message (reply in the group) rather
        /// than a 1:1.
        #[arg(long)]
        group: bool,

        /// Fixture mode: bind an ephemeral session to the addressed agent and
        /// have it reply with this text, exercising the full round-trip.
        #[arg(long)]
        session_reply: Option<String>,

        /// Test-only composed-turn fixture: inject this draft through the real
        /// finalize → outbox → delivery path without spawning a model.
        #[arg(
            long,
            hide = true,
            conflicts_with_all = ["session_reply", "compose", "compose_error"]
        )]
        composed_reply: Option<String>,

        /// Real-turn mode: drive the converse turn through the production
        /// one-shot `claude` composer (no fixture), capturing an actual
        /// session-generated answer. Requires a loadable wg config and auth.
        #[arg(long)]
        compose: bool,

        /// Induced-failure mode: inject a failing composer so the fail-fast +
        /// graceful "glitched" follow-up path is provable through the binary
        /// without a live model.
        #[arg(long)]
        compose_error: bool,
    },

    /// Drive the voice-note path end-to-end from a recording FILE: detect →
    /// transcribe → inject (task telegram-voice-notes).
    ///
    /// Reads `--file` as if it were an inbound Telegram `voice` note, POSTs the
    /// bytes to a transcription gateway, classifies the response, and prints the
    /// outcome: the transcript that WOULD be injected as the message body (and
    /// how the fast lane would classify it), or the in-persona failure line.
    ///
    /// This is the credential-free scripted-test seam. Pass `--stub-ok <text>`
    /// or `--stub-reason <reason>` to drive the whole path against a STUB gateway
    /// (no live whisper) — the smoke scenario uses this. Without a stub it POSTs
    /// to the real gateway at `--gateway` (or `CASA_GATEWAY_URL`).
    Voice {
        /// Path to a recording file (e.g. an OGG/Opus voice note) to feed in.
        #[arg(long)]
        file: PathBuf,

        /// Content-Type to advertise for the bytes. Defaults to `audio/ogg`
        /// (a Telegram voice note). ffmpeg sniffs the real container anyway.
        #[arg(long, default_value = "audio/ogg")]
        mime: String,

        /// Recognition language to pass as `?lang=` (empty → the gateway's own
        /// configured default).
        #[arg(long, default_value = "")]
        lang: String,

        /// Gateway base URL for the real transcribe POST. Defaults to
        /// `CASA_GATEWAY_URL` / the fixed kiosk port.
        #[arg(long)]
        gateway: Option<String>,

        /// STUB mode: skip the real gateway and pretend it returned
        /// `{ok:true, text:<this>}` — drives detect→transcribe→inject with no
        /// live whisper engine.
        #[arg(long)]
        stub_ok: Option<String>,

        /// STUB mode: pretend the gateway returned `{ok:false, reason:<this>}`
        /// (e.g. `unconfigured`, `silence`, `decode-failed`) so each honest
        /// failure line is provable through the binary.
        #[arg(long)]
        stub_reason: Option<String>,
    },

    /// Drive the reminder engine: list, dry-run, register, or fire scheduled nudges
    ///
    /// Reads reminder-shaped rows from the current weekly plan's `## 3. Calendar`
    /// table (`⏰ Reminder: …`) plus the ad-hoc store, and decides what to send at
    /// `--now`. `--list` prints every known reminder with its fired/unfired state;
    /// `--dry-run` prints what WOULD fire now without sending or recording (the
    /// credential-free scripted-test seam); `--add "<remind me … >"` registers an
    /// ad-hoc reminder and prints the one-line confirmation. With no flag it fires
    /// due reminders for real — DMing each recipient via their bound bot, recording
    /// each in `.casa/reminders-state.json` first so it fires exactly once.
    Remind {
        /// List all known reminders (plan + ad-hoc) with fired state, then exit.
        #[arg(long)]
        list: bool,

        /// Show what WOULD fire at `--now` without sending or recording state.
        #[arg(long = "dry-run")]
        dry_run: bool,

        /// Register an ad-hoc reminder from a natural request and print the
        /// confirmation, e.g. `--add "remind me Thursday to defrost the trout"`.
        #[arg(long)]
        add: Option<String>,

        /// Recipient display name for `--add` (defaults to the household default).
        #[arg(long)]
        recipient: Option<String>,

        /// READ a reminder back: answer a question about what is already set,
        /// e.g. `--ask "what date and time is the reminder to call the dentist
        /// set for?" --as Theo`. The answer comes from the persisted plan rows +
        /// ad-hoc list — never from the question — so a question asserting the
        /// wrong date is corrected, not agreed with. Writes nothing.
        #[arg(long)]
        ask: Option<String>,

        /// Who is asking, as a family display name. REQUIRED with `--ask`: the
        /// answer is scoped to that person's own reminders (plus the ones
        /// addressed to nobody), so one member can never read another's.
        #[arg(long = "as")]
        asker: Option<String>,

        /// Override "now" as `YYYY-MM-DDTHH:MM` (local wall clock) for
        /// deterministic tests; defaults to the system clock.
        #[arg(long)]
        now: Option<String>,
    },

    /// Report a conversational task's progress back to the chat it came from
    ///
    /// Closes the back-and-forth loop: when a persona created a task from a chat
    /// ask (a 1:1 DM, the family group, or the kiosk pane), this sends the
    /// "on it" / "done, here's what changed" / honest-snag line back to that
    /// exact chat, in the composing persona's voice via their bot — paced
    /// through the daily-digest choke point (time-critical but capped) and fired
    /// exactly once per (task, event). With a `<task-id>` it reports on that one
    /// task; with none it scans every origin-stamped task. `--dry-run` prints
    /// what would be sent where (credential-free), sending nothing.
    Lifecycle {
        /// Task id to report on; omit to scan every origin-stamped task.
        task_id: Option<String>,

        /// Print what would be sent where, without sending or recording state.
        #[arg(long = "dry-run")]
        dry_run: bool,

        /// Override "now" as `YYYY-MM-DDTHH:MM` (local wall clock) for
        /// deterministic tests; defaults to the system clock.
        #[arg(long)]
        now: Option<String>,

        /// Credential-free cross-surface seam: run the REAL tick and the REAL
        /// casa-feed mirror, but record each Telegram send instead of hitting the
        /// network (every send is treated as confirmed). Lets a smoke test prove a
        /// group report-back lands in the pane feed AND is "sent" exactly once,
        /// without a live bot. Still records/persists the FiredLog + pacing state.
        #[arg(long = "mock-send", hide = true)]
        mock_send: bool,
    },

    /// Flush each family member's ONE calm morning digest (the daily-digest cron)
    ///
    /// The production caller the daily 12:00 UTC `daily-digest` cron runs: the
    /// digest engine (one-calm-daily) queues every bundled + overflow proactive
    /// item per person; this emits the single `Today: …` morning message, sends
    /// it via the recipient's bot, and mirrors it to the canonical pane ledger —
    /// the same one-path contract the lifecycle report-backs obey. At most one
    /// digest per person per day; a failed send keeps the queue for the next
    /// tick. `--dry-run` prints what would go to whom without sending.
    Digest {
        /// Print what would be sent to whom, without sending or recording state.
        #[arg(long = "dry-run")]
        dry_run: bool,

        /// Override "now" as `YYYY-MM-DDTHH:MM` (local wall clock) for
        /// deterministic tests; defaults to the system clock.
        #[arg(long)]
        now: Option<String>,

        /// Credential-free cross-surface seam: run the REAL tick and the REAL
        /// casa-feed mirror, but record each Telegram send instead of hitting the
        /// network. Lets a smoke test prove the morning digest lands in the pane
        /// ledger AND is "sent", without a live bot.
        #[arg(long = "mock-send", hide = true)]
        mock_send: bool,
    },

    /// Fulfil an accepted WEEK-START offer: draft this week's plan (test seam)
    ///
    /// The engine half of the week-start promise (task `week-start-engine`).
    /// When the calendar-current week has no plan of record, every write that
    /// belongs to one is refused with an offer — "This week isn't set up yet —
    /// want me to start it?" — and a bare "yes" is rewritten by the gateway into
    /// an explicit ask that carries the family's original request QUOTED inside
    /// it (production web inbound drops the structured continuation field, so
    /// the words are all that survive). This command runs the exact lane that
    /// ask hits ([`worksgood::notify::week_start`]): it prints whether the
    /// message is recognized and what carriage it holds, and — with `--apply
    /// --root <dir>` — really drafts the week under that project's `plans/`,
    /// with every carried request applied and verified from disk.
    ///
    /// Credential-free: no bot, no token, no network, no model. Never point
    /// `--apply` at the live family project.
    WeekStart {
        /// The dispatched message (the rewritten acceptance).
        message: String,

        /// Project root holding `plans/`. Required with `--apply`.
        #[arg(long)]
        root: Option<PathBuf>,

        /// Override "today" as `YYYY-MM-DD` — which week gets drafted.
        #[arg(long)]
        now: Option<String>,

        /// Really draft the week under `--root` (a scratch project).
        #[arg(long)]
        apply: bool,

        /// The gateway's opaque occurrence id for this accepted turn. With
        /// `--apply` the draft is journaled against it, so a dispatcher refire
        /// carrying the SAME id reports the stored outcome instead of drafting
        /// a second time. Falls back to `WG_TURN_ID`.
        #[arg(long = "turn-id")]
        turn_id: Option<String>,

        /// The gateway's canonical ATTEMPT id for this delivery of that
        /// occurrence. The draft is journaled against `(turn, attempt)`: the
        /// same pair arriving again is a refire and replays, while a NEW attempt
        /// on the same turn is the gateway self-healing a delivery that never
        /// reached the family and is answered rather than suppressed. Falls back
        /// to `WG_ATTEMPT_ID`; omitting it keeps the turn-only legacy key.
        #[arg(long = "attempt-id")]
        attempt_id: Option<String>,

        /// Recognize only — the default. Accepted for symmetry with the other
        /// seams.
        #[arg(long = "dry-run")]
        dry_run: bool,
    },

    /// What does a SHOPPING-LIST sentence do? (mutation-language test seam)
    ///
    /// Runs the exact shopping lane a family message hits
    /// ([`worksgood::notify::fast_lane::classify`] over the vocabulary in
    /// [`worksgood::notify::shopping_language`]) and prints the verdict: `add`,
    /// `remove`, `ask` (an implausible item / a held ask / "which item?"), or
    /// `none` (the composer answers). Credential-free and, by default, side-effect
    /// free — nothing is sent and no plan is touched.
    ///
    /// `--apply --root <dir>` additionally runs the REAL write against that
    /// project's `plans/` so a scratch project can prove end-to-end that a removal
    /// phrasing really removes and an ask writes nothing. Never point `--apply` at
    /// the live family project.
    ///
    /// It is the whole fast lane, not only the shopping half: with `--now
    /// YYYY-MM-DDTHH:MM` and `--calendar-owner <name>` it is the credential-free
    /// REAL-BINARY seam for the reminder lane too — the verdict, the family-voice
    /// reply, and (with `--apply`) the calendar row that was actually written.
    Shopping {
        /// The family sentence to classify.
        text: String,

        /// Project root holding `plans/`. Required with `--apply`.
        #[arg(long)]
        root: Option<PathBuf>,

        /// Override "today" as `YYYY-MM-DD` for deterministic runs.
        #[arg(long)]
        today: Option<String>,

        /// Override "now" as `YYYY-MM-DDTHH:MM` — the full wall-clock pin the
        /// lane needs to decide whether a reminder for "Monday at 9" is still
        /// AHEAD. `--today` alone anchors at the live clock (or midnight for
        /// another day), which cannot express "03:20 on that Monday"; a
        /// scripted test of the elapsed-clock contract must use this.
        #[arg(long)]
        now: Option<String>,

        /// Family display name to file a reminder row under, as the household's
        /// configured calendar owner. Required for `--apply` to write a reminder;
        /// without it a reminder falls back and the plan is left untouched.
        #[arg(long = "calendar-owner")]
        calendar_owner: Option<String>,

        /// Run the real plan write/removal against `--root` (a scratch project).
        #[arg(long)]
        apply: bool,

        /// Classify only — the default. Accepted for symmetry with the other seams.
        #[arg(long = "dry-run")]
        dry_run: bool,
    },

    /// Audit whether a composed reply's PROMISE would leave an artifact
    ///
    /// The promise-action parity test seam: runs the exact pattern-based
    /// classifier the conversational turn uses ([`worksgood::notify::parity`])
    /// over `<reply-text>` and prints whether the reply commits to an action or
    /// a standing preference, whether it already carries a `TASK_CREATE:` tail,
    /// and — the whole point — whether there is a MISMATCH (a promise with no
    /// artifact) that would trigger the retry-then-fallback path. Credential-free
    /// and side-effect-free; nothing is sent and no task is created. `--human`
    /// supplies the original ask so the fallback task title can be previewed.
    Parity {
        /// The composed reply text to audit.
        reply_text: String,

        /// The original human ask. With it, the audit is the INTENT-AWARE one the
        /// live turn runs (conditional capability copy on a turn that requested
        /// nothing is not a promise) and the output also says whether a correction
        /// tail would be appended. Without it, the reply is audited alone.
        #[arg(long)]
        human: Option<String>,

        /// Accepted for symmetry with the other seams; this command never has
        /// side effects, so it is always effectively a dry run.
        #[arg(long = "dry-run")]
        dry_run: bool,
    },

    /// The CAPABILITY act test seam: is this "what can you help with?", and what
    /// does the household answer?
    ///
    /// Runs the exact pure classifier + composer the live conversational turn uses
    /// ([`worksgood::notify::capability`]) over `<text>`: whether the turn is a bare
    /// capability ask, and the answer assembled from `--root`'s `household.toml`
    /// (every lane and every helper name comes from the configured `[[agent]]`
    /// blocks — nothing shipped). Credential-free and side-effect-free: nothing is
    /// sent, nothing is created. This is how "does a capability ask still invent
    /// work?" is answerable without a live family group.
    Capability {
        /// The human turn to classify (and answer, when it is a capability ask).
        text: String,

        /// Project root holding `household.toml`. With no configured ownership
        /// there is no honest answer, and the command says so.
        #[arg(long)]
        root: Option<PathBuf>,

        /// Accepted for symmetry with the other seams; this command never has
        /// side effects, so it is always effectively a dry run.
        #[arg(long = "dry-run")]
        dry_run: bool,
    },

    /// The single-owner routing test seam: who owns a conversational ask?
    ///
    /// Runs the exact pure classifier the conversational turn uses
    /// ([`worksgood::notify::ownership`]) over `<ask>` and prints the resolved
    /// household [`Domain`](worksgood::notify::ownership::Domain) and the single
    /// persona that OWNS it (from `--root`'s `household.toml`, else the shipped
    /// Casa default). With `--persona` it also prints the routing decision —
    /// whether that voice creates the task (it is the owner) or DEFERS to the
    /// owner (off-domain guard). Credential-free and side-effect-free: nothing is
    /// sent and no task is created. This is how "why did Mira take on a cooking
    /// task?" is answerable without a live group.
    Owner {
        /// The human ask to classify and route.
        ask: String,

        /// The composing persona id (e.g. `mira`). When given, the decision
        /// (owner vs defer) for THIS voice is printed too.
        #[arg(long)]
        persona: Option<String>,

        /// Project root holding `household.toml`; when omitted (or the file is
        /// absent) the shipped Casa owner map is used.
        #[arg(long)]
        root: Option<PathBuf>,

        /// Accepted for symmetry with the other seams; this command never has
        /// side effects, so it is always effectively a dry run.
        #[arg(long = "dry-run")]
        dry_run: bool,
    },

    /// Mirror one line to the casa conversation-pane feed (diagnostic)
    ///
    /// Appends a single line to `<root>/.casa/group-feed.jsonl` through the
    /// EXACT `casa_feed` writer the `wg telegram listen` process uses for an
    /// inbound group message (`--kind group`) or a relayed agent reply
    /// (`--kind agent`). Credential-free — nothing is sent to Telegram; this is
    /// the scripted entry point that lets a smoke test drive the real feed
    /// writer end-to-end without a live group. Only the six display-safe fields
    /// (ts/sender/agentId/emoji/kind/text) are written — never a token or chat
    /// id. See docs/15 §chat-split.
    FeedWrite {
        /// Project root that holds `.casa/` (the feed is created under it).
        #[arg(long)]
        root: PathBuf,

        /// `group` (a human's inbound message) or `agent` (a persona's reply).
        #[arg(long)]
        kind: String,

        /// For `--kind group`: the sender's display handle (Telegram @username).
        #[arg(long)]
        sender: Option<String>,

        /// For `--kind agent`: the replying persona id (e.g. `nora`).
        #[arg(long)]
        agent_id: Option<String>,

        /// The message text to mirror.
        #[arg(long)]
        text: String,

        /// Optional opaque source id (docs/20 §2) stamped as `srcId` on a
        /// `--kind group` line, for durable read-side dedupe. Passing the SAME
        /// value twice reproduces a listener re-delivery: the gateway collapses
        /// both physical lines to one pane message. Not a secret.
        #[arg(long)]
        src_id: Option<String>,

        /// The RAW accepted turn id (`web-turn-<uuid v4>`) this row belongs to,
        /// stamped verbatim as `turnId`. Falls back to `WG_TURN_ID`. A hashed
        /// `web-turn-<64hex>` (the engine's INTERNAL idempotency key), an
        /// all-hyphen placeholder or a wrong-version uuid is REFUSED — no row is
        /// written — because an id that cannot join the gateway's rows certifies
        /// nothing while making every row read as unproven.
        #[arg(long)]
        turn_id: Option<String>,

        // ONE PARAGRAPH ON PURPOSE. clap renders only a doc comment's FIRST
        // paragraph into `--help`; a blank `///` line pushes everything after it
        // into a long help this subcommand does not print. The marker sentence
        // below has to REACH `--help`, so the rationale stays out here in
        // ordinary comments rather than being silently dropped from the text a
        // twin reads.
        //
        // LOAD-BEARING TEXT: the gateway's cross-impl twin
        // (`claw3d-bridge/test/replyPhaseEngineTwin.test.mjs`) reads "REQUIRED
        // whenever the row is turn-bound" out of `telegram feed-write --help` to
        // tell a binary that carries this contract from one that predates it. It
        // cannot probe the BEHAVIOUR instead, because the behaviour — the refusal
        // — is the thing it asserts, so a stale binary would exempt itself.
        // Change the wording and that twin skips loudly rather than lying; change
        // it in both places.
        //
        // WHY THERE IS NO DEFAULT: this used to default to `final`, the strongest
        // of the five and the one the turn's one-final reservation is keyed on,
        // so a caller that named a turn and declared nothing silently claimed to
        // be that turn's single answer — and the writer's own default walked past
        // the validator that refuses an unstamped turn-bound row.
        //
        // `addendum` IS THE v9.2 MEMBER (docs/schemas/receipt-addendum-phase-
        // decision-2026-08-07.md, in the gateway tree): a second voice's part of
        // ONE answer — turn-bound and receipted, never the final. It is listed
        // here because this help text is what a caller reads before choosing a
        // word, and a word the help does not name is a word nobody passes.
        /// Which phase of the turn this row is: `ack`, `final`, `addendum`,
        /// `watchdog` or `failure`. Stamped by the writer, which knows; deriving
        /// it from the text later is how a watchdog line gets counted as the
        /// turn's final answer. REQUIRED whenever the row is turn-bound
        /// (`--turn-id` or `WG_TURN_ID`), with no default — an unstamped
        /// turn-bound agent row is a receipt/observe v9.1 required negative. A
        /// row with no turn needs no phase: there is no turn for it to be a
        /// phase of.
        #[arg(long)]
        reply_phase: Option<String>,

        /// Why this row legitimately has NO delivery receipt. The schema's
        /// closed set: `telegram-inbound`, `system-notice-pane-only`,
        /// `legacy-preboundary`. A row with neither a turn id nor one of these
        /// is UNBOUND, and a sealed run (`.casa/feed-seal.json`) refuses to
        /// write an unbound agent row at all. An `--kind agent` row may not
        /// claim ANY of them: a helper line that reached the family has a
        /// delivery, and a delivery is proven by a receipt.
        #[arg(long)]
        non_relay_type: Option<String>,

        /// The transport's OWN answer for this row — the positive Bot API
        /// `message_id` the send returned. Supplying it (with a `--turn-id`)
        /// makes the writer append the ENGINE's receipt for the row through the
        /// same seam the listener uses. Absent, no receipt is written: there is
        /// no delivery to prove, and minting one would forge the very link the
        /// ledger exists to establish.
        #[arg(long)]
        message_id: Option<String>,

        /// The bot that PHYSICALLY sent the message, for the receipt's
        /// transport-scope id. Not the semantic reply role: one role can be
        /// spoken by different bots across a rotation, and "whose token sent
        /// it" is the question a delivery dispute turns on. Defaults to
        /// `--agent-id`.
        #[arg(long)]
        bot_id: Option<String>,
    },

    /// Classify an inbound message exactly as `wg telegram listen` would
    ///
    /// Runs the real `classify_inbound_message` — the pure, filesystem-only core
    /// of the listener's inbound branch — against your `.wg` (bindings, graph,
    /// `notify.toml`), without sending anything. Prints the decision: `confirmed`
    /// (onboarding YES), `routed` (recorded on an awaiting-human task), or
    /// `unmatched` (falls through to the conversational composer). This is the
    /// diagnostic for the pr51-auth swallow: a CONFIRMED human's chat turn that
    /// the hardened awaiting-task auth rejects MUST classify `unmatched`, never
    /// be silently consumed.
    Classify {
        /// Receiving channel_type: `telegram` or `telegram:<bot_id>` (the
        /// elected bot in a group).
        #[arg(long, default_value = "telegram")]
        channel: String,

        /// The Telegram user id of the sender.
        #[arg(long)]
        sender: String,

        /// The message body.
        #[arg(long)]
        message: String,
    },

    /// Show whether a group message runs a DISCUSSION ROUND (diagnostic)
    ///
    /// Runs the exact `elect_responders` decision plus the `is_discussion_ask`
    /// gate the `wg telegram listen` listener uses to split a collective election
    /// into a multi-voice discussion round (sequenced in-voice takes plus a
    /// synthesis from the configured coordination owner) vs independent roster
    /// replies. Prints the category — `discussion-round`,
    /// `collective-greeting`, `single-voice`, or `silence` — and, for a round,
    /// the voices in contribution order plus the synthesizer, WITHOUT sending
    /// anything. Reads presentation/order from the current project's
    /// `household.toml` and bot bindings from `notify.toml`.
    Discuss {
        /// The group message text (e.g. "can you guys discuss dinner and find consensus?")
        message: String,
    },

    /// Decide command-vs-election for a raw Telegram update, as the listener would
    ///
    /// Feeds a raw `getUpdates` element through the SAME boundary the
    /// `wg telegram listen` listener uses — `decode_update` (which reads the
    /// Telegram entities), then the `command_gate` (is this a genuine slash
    /// command?) and `elect_responders` (who answers) — and prints the decision
    /// WITHOUT sending anything. This is the `fix-command-leaks` diagnostic: a
    /// bare `?` or an `@mention ?` must decide `conversation` with ZERO commands
    /// and never leak the operator claim/done reference; a real `/help` must
    /// decide the family command. Reads bots from the current project's
    /// `notify.toml`.
    Decide {
        /// The raw update JSON, inline or `@path/to/update.json` to read a file.
        update: String,
    },

    /// Make a web-origin (kiosk pane) message a first-class group turn
    ///
    /// The kiosk conversation pane only RELAYED a line into the family Telegram
    /// group via a bot — and Telegram bots never see other bots' messages, so
    /// the listener's election/conversation pipeline NEVER ran on a kiosk-typed
    /// message (it was posted and never answered). This runs the SAME pipeline
    /// the `wg telegram listen` listener runs on a group message — election
    /// (@mention / addressed name / collective / concierge / silence) then the
    /// conversation composer against the elected persona's bound session —
    /// WITHOUT a live socket. Replies go out to the group via each elected
    /// persona's OWN bot AND are mirrored into `.casa/group-feed.jsonl` so the
    /// kiosk pane shows them. The gateway shells out to this on
    /// `POST /conversation/send`. Bot-authored replies are dropped by the
    /// listener's bot-loop guard, so the group mirror is never double-answered.
    WebInbound {
        /// The web session's human identity — a `humanId` from `GET /auth/me`
        /// (e.g. `theo`), or the household default display name (`Theo`) while
        /// `web-identity-sign` is unmerged. Resolved to the confirmed human's
        /// binding so the composer answers grounded.
        #[arg(long)]
        sender: String,

        /// The message the human typed in the kiosk conversation pane.
        #[arg(long)]
        message: String,

        /// The group chat id to reply in. Defaults to the configured
        /// `telegram.chat_id` (the family group).
        #[arg(long)]
        chat_id: Option<String>,

        /// Use this configured persona as the default contact for an otherwise
        /// unaddressed general ask. The id is opaque and must resolve through the
        /// current bot configuration. This is deliberately an explicit CLI
        /// contract with the gateway: exactly one of `--default-owner` and
        /// `--no-default-owner` is required, so an older engine rejects a new
        /// gateway's invocation instead of silently choosing another voice.
        #[arg(
            long,
            value_name = "OPAQUE_ID",
            required_unless_present = "no_default_owner",
            conflicts_with = "no_default_owner"
        )]
        default_owner: Option<String>,

        /// Declare that this household currently has no designated default
        /// contact. General asks return `needs-contact` without composing or
        /// sending; explicit names, domains, collective asks, replies, and a
        /// positive owner pin keep their normal routing.
        #[arg(
            long,
            required_unless_present = "default_owner",
            conflicts_with = "default_owner"
        )]
        no_default_owner: bool,

        /// Pin the DELIVERING voice to one exact canonical agent id for a
        /// domain-owned heavy turn (task `owner-pin-engine`). A configured
        /// nonblank `agent_id` is authoritative; the bot-table key is used only
        /// when that binding is absent or blank. The explicit flag wins over the
        /// internal/manual `WG_OWNER_PIN` compatibility transport. An
        /// unresolved or ambiguous supplied pin is rejected before compose or
        /// send instead of silently re-electing another voice.
        #[arg(long)]
        owner: Option<String>,

        /// Run the real election + planning and report who WOULD answer, but
        /// send nothing (credential-free scripted-test seam, like
        /// `wg telegram elect` / `discuss`).
        #[arg(long)]
        dry_run: bool,
    },

    /// Print the assembled compose prompt for a message (diagnostic, no model)
    ///
    /// The credential-free scripted-test seam for the composer's CONTEXT
    /// (sibling of `wg telegram elect` / `discuss` / `decide` / `photo-plan`).
    /// Runs the exact production prompt assembly the conversation composer uses
    /// — the persona's session summary, the family's real calendar/week
    /// grounding, its corrections, and the three gateway-forwarded context
    /// blocks (`WG_THREAD_CONTEXT`, `WG_WEEK_CONTEXT`, `WG_MEMORY_CONTEXT`) — and
    /// prints the prompt to stdout. NO model is spawned, nothing is sent, and no
    /// credential is needed: composition is stubbed by simply stopping at the
    /// prompt. Use it to prove what the model is really handed (e.g. that
    /// durable family memory is injected, and ranked below live state).
    ComposePrompt {
        /// The message a human sent (the turn to assemble a prompt for).
        #[arg(long)]
        message: String,

        /// The persona whose voice the prompt is assembled for. Defaults to the
        /// project-local coordination owner from household.toml.
        #[arg(long)]
        agent: Option<String>,

        /// The bound chat session to read voice + recent turns from (a session
        /// uuid or a bound agent name). Defaults to `--agent`; an unknown ref
        /// just yields no summary/history (the fresh-session prompt).
        #[arg(long)]
        session: Option<String>,
    },

    /// Diagnose the PHOTO → shopping-list vision pipeline WITHOUT a network
    ///
    /// The credential-free scripted-test seam for task `photo-to-shopping`
    /// (sibling of `wg telegram decide` / `elect`). Feeds a raw `getUpdates`
    /// element — or a JSON ARRAY of them (an album) — through the SAME boundary
    /// the listener uses: `decode_update` (photo `file_id`, caption, media
    /// group), `coalesce_album` (one turn per album), then `elect_responders`
    /// (who a captioned photo routes to). With `--reply` + `--list` it also
    /// parses the model's `SHOPPING_UPDATE:` tail and prints the exact list
    /// mutations that WOULD be applied through the gateway endpoints — proving
    /// the vision→toggle/add mapping deterministically, without a bot or a
    /// gateway. Nothing is downloaded and nothing is sent.
    PhotoPlan {
        /// The raw update JSON — a single object, or a JSON array (an album).
        /// Inline, or `@path/to/update.json` to read a file.
        update: String,

        /// A fixture vision REPLY (the model's text, including the trailing
        /// `SHOPPING_UPDATE: have=[…]; need=[…]` directive) to parse and plan.
        /// When omitted, only routing + album coalescing are reported.
        #[arg(long)]
        reply: Option<String>,

        /// The current shopping list as `GET /shopping.json` JSON (`{groups:[…]}`),
        /// inline or `@path`. Defaults to an empty list.
        #[arg(long)]
        list: Option<String>,
    },

    /// Scratch-only replay harness for the durable photo mutation boundary
    #[command(hide = true)]
    PhotoReplay {
        /// Raw Telegram update JSON, inline or `@path`.
        update: String,

        /// Fixture vision reply, including any `SHOPPING_UPDATE:` tail.
        #[arg(long)]
        reply: String,

        /// Fixture `GET /shopping.json` body, inline or `@path`.
        #[arg(long)]
        list: String,

        /// Local image copied by the stub downloader for each Telegram file id.
        #[arg(long)]
        mock_image: PathBuf,

        /// JSONL artifact receiving one row per stubbed mutation turn.
        #[arg(long)]
        mock_mutation_log: PathBuf,

        /// JSONL artifact receiving each successful stubbed send.
        #[arg(long)]
        mock_send_log: PathBuf,

        /// Make this invocation's stub transport fail before recording a send.
        #[arg(long)]
        fail_send: bool,
    },
}
