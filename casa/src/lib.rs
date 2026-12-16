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

/// `worksgood::service`, with the vision one-shot Casa needs alongside its `llm` calls.
pub mod service {
    pub use worksgood::service::*;
    pub mod llm {
        pub use crate::engine_ext::run_model_oneshot_with_images;
        pub use worksgood::service::llm::*;
    }
}
