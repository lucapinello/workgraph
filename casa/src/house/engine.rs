//! The stock WG service of one house: its settings, starting it, stopping it.

use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use worksgood::config::Config;

use super::{House, running, stop_all};

/// What a helper is told. It replaces WG's own instructions, which are for programmers: commit,
/// push, and write to people in the group.
const PROMPT: &str = include_str!("helper_prompt.md");

/// Write what WG has to know about this house.
///
/// WG reads its settings from `worksgood.toml` and, once that exists, from nowhere else. A single
/// `wg config set` creates it, and would so switch off everything in `.wg/config.toml`. Therefore
/// Casa owns the file and makes it from the household's settings each time WG starts. An update of
/// Casa reaches every house the same way.
fn prepare(house: &House) -> Result<()> {
    let own = super::settings(&house.wg)?;
    let program = std::env::current_exe()?;
    let write = |path: &Path, text: String| {
        if let Some(folder) = path.parent() {
            std::fs::create_dir_all(folder)?;
        }
        worksgood::atomic_file::write_atomic(path, text)
            .with_context(|| format!("could not write {}", path.display()))
    };
    write(&house.root.join("worksgood.toml"), for_wg(&own)?)?;
    write(&house.wg.join("executors/claude.toml"), launcher(&program)?)
}

const MADE_BY_CASA: &str = "# Casa writes this file each time it starts WG. Changes here do not \
last;\n# the household's own settings are in .wg/config.toml.\n";

/// What the helpers run on: the one that was chosen on the setup page or under Settings. Houses
/// from before may have it only in one of the two other places.
fn model(own: &Config) -> Result<&str> {
    let chosen = own.models.default.as_ref().and_then(|m| m.model.as_deref());
    let places = [
        chosen,
        own.coordinator.model.as_deref(),
        Some(&own.agent.model),
    ];
    let mut named = places.into_iter().flatten().filter(|m| !m.is_empty());
    let model = named.next().unwrap_or("claude:sonnet");
    ensure!(
        model.starts_with("claude:"),
        "the helpers are set to run on {model}, but this Casa runs them on Claude only; choose a \
         Claude model on the Settings page, under Brains"
    );
    Ok(model)
}

fn for_wg(own: &Config) -> Result<String> {
    let model = model(own)?;
    let settings = json!({
        "schema_version": 1,
        "agent": { "model": model },
        "dispatcher": {
            "model": model,
            "max_agents": own.coordinator.max_agents,
            "agent_timeout": own.coordinator.agent_timeout,
            "archive_retention_days": own.coordinator.archive_retention_days,
            "poll_interval": 5,
            // Helpers work in the house folder. In a copy of it, their files would be lost.
            "worktree_isolation": false,
            // The family talks to the helpers, not to WG.
            "coordinator_agent": false,
            // Waiting for Claude is the keeper's job.
            "on_provider_failure": "continue",
        },
        // A household has no use for scores, and each one is another paid run.
        "agency": {
            "auto_evaluate": false,
            "auto_assign": false,
            "flip_enabled": false,
            "auto_triage": false,
            "auto_place": false,
            "auto_create": false,
            "auto_evolve": false,
        },
    });
    Ok(format!("{MADE_BY_CASA}\n{}", toml::to_string(&settings)?))
}

/// How WG starts a helper: through [`super::helper`], with [`PROMPT`].
fn launcher(program: &Path) -> Result<String> {
    let claude = "helper claude --print --verbose --output-format stream-json --permission-mode \
                  bypassPermissions";
    let launcher = json!({
        "executor": {
            "type": "claude",
            "command": program,
            "args": claude.split_whitespace().collect::<Vec<_>>(),
            "prompt_template": { "template": PROMPT },
        },
    });
    Ok(format!("{MADE_BY_CASA}\n{}", toml::to_string(&launcher)?))
}

pub fn is_running(house: &House) -> Result<bool> {
    let said = house.wg(&["--json", "service", "status"])?;
    let status: Value = serde_json::from_str(&said).context("`wg service status` gave no JSON")?;
    Ok(status["status"] == "running" && is_there(house)?)
}

/// WG takes any program for its service that has the number it wrote down. After a power cut that may be
/// anybody's, so look for the service itself, or for the supervisor that is about to bring it back.
fn is_there(house: &House) -> Result<bool> {
    Ok(!running(house, "service daemon")?.is_empty()
        || !running(house, "service supervise")?.is_empty())
}

/// The release of WG that this was built with. It is the only one that it can run: the two share the
/// task list, and another release may write it differently.
fn made_for() -> Option<&'static str> {
    let manifest = include_str!("../../../Cargo.toml");
    let version = |l: &'static str| l.strip_prefix("version = \"")?.strip_suffix('"');
    manifest.lines().find_map(version)
}

/// Safe to call when it already runs. WG puts its own supervisor around the service, so a crash is
/// repaired without us; the keeper covers a reboot, or the supervisor itself going away.
pub fn start(house: &House) -> Result<()> {
    let found = house.wg(&["--version"])?;
    let found = found.split_whitespace().last().unwrap_or("unknown");
    let needed = made_for().context("no version")?;
    ensure!(
        found == needed,
        "this Casa needs wg {needed}, and the one on this computer is {found}; \
         run `casa install-wg --force`"
    );
    house.check_moved_in()?;
    prepare(house)?;
    forget_the_old_place(house)?;
    if !is_there(house)? {
        forget(&house.wg.join("service/state.json"))?;
    }
    house.wg(&["service", "start"]).map(drop)
}

fn forget(file: &Path) -> Result<()> {
    match std::fs::remove_file(file) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("could not remove {}", file.display()))
        }
        _ => Ok(()),
    }
}

/// WG notes in the `.git` folder which `.wg` belongs to it, by its place on the disk, and starts with no
/// other. It is another one after a backup was put back or the house came to another disk, and a Mac may
/// number its disks anew when it restarts. We know our house by the mark inside, see
/// [`House::check_moved_in`], so WG may forget the place and note it again.
fn forget_the_old_place(house: &House) -> Result<()> {
    let mut git = Command::new("git");
    git.arg("-C").arg(&house.root);
    let git = git.args(["rev-parse", "--git-common-dir"]).output();
    let Some(git) = git.ok().filter(|git| git.status.success()) else {
        return Ok(()); // Then WG takes no note either.
    };
    let git = house.root.join(String::from_utf8(git.stdout)?.trim());
    forget(&git.join("wg-control-plane/identity.json"))
}

/// Stop the service and everything that would bring it back.
///
/// `wg service stop` refuses on a Mac: v0.2.0 identifies a process by its start time, which it can
/// only read on Linux. The service shuts down cleanly when its supervisor is asked to, so do that.
pub fn stop(house: &House) -> Result<()> {
    if is_running(house)? && house.wg(&["service", "stop"]).is_err() {
        stop_all(house, "service supervise")?;
    }
    stop_all(house, "service daemon")
}

#[cfg(test)]
mod tests {
    use super::*;
    use worksgood::project_config::validate_project_payload;

    #[test]
    fn wg_accepts_the_settings_and_they_keep_what_the_household_chose() {
        let dir = tempfile::tempdir().unwrap();
        let own = "[dispatcher]\nmodel = \"claude:sonnet\"\nmax_agents = 2\n\
                   [auth]\nclaude_code_oauth_token = \"secret\"\n";
        std::fs::write(dir.path().join("config.toml"), own).unwrap();
        let made = for_wg(&Config::load(dir.path()).unwrap()).unwrap();
        assert!(!made.contains("secret"));
        let mut made: toml::Value = made.parse().unwrap();
        assert_eq!(made["dispatcher"]["model"].as_str(), Some("claude:sonnet"));
        assert_eq!(made["dispatcher"]["max_agents"].as_integer(), Some(2));
        assert_eq!(
            made["dispatcher"]["worktree_isolation"].as_bool(),
            Some(false)
        );
        made.as_table_mut().unwrap().remove("schema_version");
        validate_project_payload(&made, Path::new("worksgood.toml")).unwrap();
    }

    #[test]
    fn the_helpers_run_on_what_the_family_chose() {
        let of = |text: &str| {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("config.toml"), text).unwrap();
            model(&Config::load(dir.path()).unwrap()).map(String::from)
        };
        let older = "[agent]\nmodel = \"claude:opus\"\n[dispatcher]\nmodel = \"claude:haiku\"\n";
        let chosen = |m: &str| format!("{older}[models.default]\nmodel = \"{m}\"\n");
        assert_eq!(of(&chosen("claude:sonnet")).unwrap(), "claude:sonnet");
        assert_eq!(of(older).unwrap(), "claude:haiku");
        assert_eq!(
            of("[agent]\nmodel = \"claude:opus\"\n").unwrap(),
            "claude:opus"
        );
        assert_eq!(of("").unwrap(), "claude:sonnet");
        let other = of(&chosen("nex:ollama:qwen3")).unwrap_err().to_string();
        assert!(
            other.contains("nex:ollama:qwen3") && other.contains("Settings"),
            "{other}"
        );
    }

    #[test]
    fn it_knows_which_wg_it_belongs_to() {
        let version = made_for().unwrap();
        assert!(
            version.split('.').all(|n| n.parse::<u32>().is_ok()),
            "{version}"
        );
    }

    #[test]
    fn a_helper_gets_the_household_instructions() {
        let made = launcher(Path::new("/opt/casa/casa-wg")).unwrap();
        let made: worksgood::service::executor::ExecutorConfig = toml::from_str(&made).unwrap();
        let made = made.executor;
        assert_eq!(
            (made.executor_type.as_str(), made.args[0].as_str()),
            ("claude", "helper")
        );
        let prompt = made.prompt_template.unwrap().template;
        for needed in ["{{task_title}}", "{{task_description}}", "{{task_context}}"] {
            assert!(prompt.contains(needed), "{needed}");
        }
        assert!(!prompt.contains("telegram send"));
    }
}
