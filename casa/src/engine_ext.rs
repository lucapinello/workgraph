//! Small additions to types and modules that belong to WG.
//!
//! Each of these was once an edit inside WG's own source. They use only its public API, so
//! they can live here instead.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use worksgood::agency::human_binding::{TelegramBinding, TelegramBindingMap};
use worksgood::chat::{ChatMessage, outbox_path_ref};
use worksgood::config::Config;
use worksgood::service::llm::{LlmCallResult, run_model_oneshot};

/// The lookups the family listener needs beyond WG's own.
pub trait BindingLookup {
    /// Find a binding by human display name, case-insensitively: how a plan row's
    /// recipient resolves to the chat and bot that reach them.
    fn find_by_name_ci(&self, name: &str) -> Option<&TelegramBinding>;

    /// Resolve an inbound sender by numeric Telegram id first, then by @username. Either may
    /// be unknown. Passing both makes a confirmed human resolve whichever form their binding
    /// was created with, and whether or not they have a public @username.
    fn find_by_identity(
        &self,
        user_id: Option<&str>,
        username: Option<&str>,
    ) -> Option<&TelegramBinding>;
}

impl BindingLookup for TelegramBindingMap {
    fn find_by_name_ci(&self, name: &str) -> Option<&TelegramBinding> {
        self.bindings
            .iter()
            .find(|b| b.name.eq_ignore_ascii_case(name))
    }

    fn find_by_identity(
        &self,
        user_id: Option<&str>,
        username: Option<&str>,
    ) -> Option<&TelegramBinding> {
        if let Some(b) = user_id
            .filter(|s| !s.is_empty())
            .and_then(|id| self.find_by_user(id))
        {
            return Some(b);
        }
        let bare = username.filter(|s| !s.is_empty())?.trim_start_matches('@');
        self.bindings.iter().find(|b| {
            b.telegram_user
                .trim_start_matches('@')
                .eq_ignore_ascii_case(bare)
        })
    }
}

/// One-shot model call that attaches local images: the vision path for photo-to-shopping.
///
/// The `claude` CLI reads files referenced as `@<path>` in the prompt, so this is Claude-only;
/// any other route is refused rather than silently dropping the photo. With no images this is
/// exactly [`run_model_oneshot`]. Paths are never logged.
pub fn run_model_oneshot_with_images(
    config: &Config,
    model_spec: &str,
    prompt: &str,
    image_paths: &[PathBuf],
    timeout_secs: u64,
) -> Result<LlmCallResult> {
    if image_paths.is_empty() {
        return run_model_oneshot(config, model_spec, prompt, timeout_secs);
    }
    if !model_spec.starts_with("claude:") {
        bail!(
            "vision (image) one-shot needs the Claude CLI, but the model is {model_spec:?}; \
             set WG_TELEGRAM_COMPOSE_MODEL to a claude model"
        );
    }
    run_model_oneshot(
        config,
        model_spec,
        &build_image_prompt(prompt, image_paths),
        timeout_secs,
    )
}

/// Append `@<abs-path>` mentions so the CLI attaches each image whatever its cwd.
fn build_image_prompt(prompt: &str, image_paths: &[PathBuf]) -> String {
    let mut out = format!("{prompt}\n\nImages to look at:\n");
    for p in image_paths {
        let abs = std::fs::canonicalize(p).unwrap_or_else(|_| p.clone());
        out.push_str(&format!("@{}\n", abs.display()));
    }
    out
}

/// Replace one session outbox message's family-visible text by id.
///
/// The conversation bridge consumes replies another session process already appended, so its
/// family-voice guard runs after that append. This keeps the stored copy identical to what was
/// sent, without disturbing neighbouring messages.
pub fn edit_outbox_message_ref(
    workgraph_dir: &Path,
    session_ref: &str,
    message_id: u64,
    new_content: &str,
) -> Result<()> {
    let path = outbox_path_ref(workgraph_dir, session_ref);
    if !path.exists() {
        return Ok(());
    }
    let _lock = OutboxLock::exclusive(&path)?;
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("Failed to read {}", path.display()))?;
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        // A line this version cannot parse is kept byte for byte, never dropped.
        match serde_json::from_str::<ChatMessage>(line) {
            Ok(mut msg) if msg.id == message_id => {
                msg.content = new_content.to_string();
                out.push_str(
                    &serde_json::to_string(&msg).context("Failed to serialize chat message")?,
                );
            }
            _ => out.push_str(line),
        }
        out.push('\n');
    }
    // Write-then-rename through the same sibling path WG's own rewrite uses. The exclusive lock
    // above is what makes the fixed name safe.
    let tmp = path.with_extension("jsonl.tmp");
    std::fs::write(&tmp, out).with_context(|| format!("Failed to write {}", tmp.display()))?;
    std::fs::rename(&tmp, &path).with_context(|| format!("Failed to rewrite {}", path.display()))
}

/// The same advisory lock WG takes on a chat log (`<name>.jsonl.lock`, flock), so a rewrite
/// here and an append by WG exclude each other.
struct OutboxLock {
    #[cfg(unix)]
    _file: std::fs::File,
}

impl OutboxLock {
    #[cfg(unix)]
    fn exclusive(jsonl_path: &Path) -> Result<Self> {
        use std::os::unix::io::AsRawFd;
        let lock_path = jsonl_path.with_extension("jsonl.lock");
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .with_context(|| format!("Failed to open lock file: {}", lock_path.display()))?;
        // SAFETY: `file` owns a valid descriptor for the duration of the call.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            bail!(
                "Failed to acquire lock on {}: {}",
                lock_path.display(),
                std::io::Error::last_os_error()
            );
        }
        Ok(Self { _file: file })
    }

    #[cfg(not(unix))]
    fn exclusive(_jsonl_path: &Path) -> Result<Self> {
        Ok(Self {})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map() -> TelegramBindingMap {
        let mut map = TelegramBindingMap::default();
        for (user, agent, name) in [
            ("8905550001", "human-ana", "Ana"),
            ("@bo", "human-bo", "Bo"),
        ] {
            map.add(TelegramBinding::new(
                user,
                agent,
                name,
                None,
                chrono::Utc::now(),
            ))
            .unwrap();
        }
        map
    }

    #[test]
    fn a_sender_resolves_by_id_first_and_by_username_second() {
        let m = map();
        let agent = |id, user| m.find_by_identity(id, user).map(|b| b.agent_id.clone());
        assert_eq!(
            agent(Some("8905550001"), None).as_deref(),
            Some("human-ana")
        );
        assert_eq!(
            agent(Some("8905550001"), Some("bo")).as_deref(),
            Some("human-ana")
        );
        assert_eq!(agent(Some("1"), Some("BO")).as_deref(), Some("human-bo"));
        assert_eq!(agent(None, None), None);
        assert_eq!(agent(Some(""), Some("")), None);
        assert_eq!(agent(Some("1"), Some("stranger")), None);
    }

    #[test]
    fn a_plan_row_finds_its_person_whatever_the_case() {
        assert_eq!(map().find_by_name_ci("ana").unwrap().agent_id, "human-ana");
        assert!(map().find_by_name_ci("an").is_none());
    }

    #[test]
    fn a_photo_is_refused_rather_than_dropped_on_a_non_claude_route() {
        let photo = [PathBuf::from("/nope.jpg")];
        let err = run_model_oneshot_with_images(&Config::default(), "codex:x", "p", &photo, 1)
            .unwrap_err()
            .to_string();
        assert!(err.contains("Claude"), "{err}");
    }

    #[test]
    fn rewriting_one_message_leaves_its_neighbours_alone() {
        let dir = tempfile::tempdir().unwrap();
        for (text, req) in [("one", "r1"), ("two", "r2")] {
            worksgood::chat::append_outbox_ref(dir.path(), "kitchen", text, req).unwrap();
        }
        let path = outbox_path_ref(dir.path(), "kitchen");
        let first = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .next()
            .unwrap()
            .to_string();
        std::fs::write(
            &path,
            format!(
                "{}{{\"future\":true}}\n",
                std::fs::read_to_string(&path).unwrap()
            ),
        )
        .unwrap();
        edit_outbox_message_ref(dir.path(), "kitchen", 2, "TWO").unwrap();
        let after = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = after.lines().collect();
        assert_eq!(lines[0], first);
        assert_eq!(
            serde_json::from_str::<ChatMessage>(lines[1])
                .unwrap()
                .content,
            "TWO"
        );
        assert_eq!(
            lines[2], "{\"future\":true}",
            "an unreadable line must survive"
        );
    }
}
