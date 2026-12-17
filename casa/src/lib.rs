//! Casa's household layer on top of stock WG.
//!
//! Everything here is ours. Nothing in the parent crate is edited: the layer only
//! uses what `worksgood` exposes as a library. The modules re-exported below keep the
//! paths this code was written against (`crate::graph`, `crate::config`, ...).

pub use worksgood::{
    agency, atomic_file, chat, chat_id, chat_sessions, config, cron, current_user, executor,
    format_duration, function, matrix_commands, messages, parser, provenance, query, session_lock,
    telegram_commands, vendor_history,
};

pub mod casa;
pub mod cli;
pub mod commands;
pub mod engine_ext;
pub mod graph;
pub mod house;
pub mod notify;
