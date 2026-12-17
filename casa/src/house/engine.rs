//! The stock WG service of one house: its settings, starting it, stopping it.

use std::fs::File;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use worksgood::config::Config;

use super::brain::Brain;
use super::claude::Reach;
use super::{House, lock, running, stop_all};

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
    let brain = Brain::of(&own, &house.wg)?;
    write(&house.root.join("worksgood.toml"), for_wg(&own, &brain)?)?;
    write(&house.wg.join("executors/claude.toml"), launcher(&program)?)
}

const MADE_BY_CASA: &str = "# Casa writes this file each time it starts WG. Changes here do not \
last;\n# the household's own settings are in .wg/config.toml.\n";

/// How much of the disk has to be free for a helper to start. What they write is small.
pub const ROOM: u64 = 1 << 30;

/// Where WG keeps a folder for each helper that it ever started, for compiling. They are by number, and WG
/// refuses a number that has one. In the cache of the computer, where they would be otherwise, they outlive
/// the house: whoever set it up again in the same place had helpers that could not start.
const TO_COMPILE: &str = ".wg/build-targets";

fn for_wg(own: &Config, brain: &Brain) -> Result<String> {
    let model = brain.for_wg();
    // One computer does one thing after the other; two at a time would both take too long.
    let most = if brain.at_home().is_some() {
        1
    } else {
        own.coordinator.max_agents
    };
    let settings = json!({
        "schema_version": 1,
        "agent": { "model": model },
        "dispatcher": {
            "model": model,
            "max_agents": most,
            "agent_timeout": own.coordinator.agent_timeout,
            "archive_retention_days": own.coordinator.archive_retention_days,
            "poll_interval": 5,
            // Helpers work in the house folder. In a copy of it, their files would be lost.
            "worktree_isolation": false,
            // The family talks to the helpers, not to WG.
            "coordinator_agent": false,
            // Waiting for Claude is the keeper's job.
            "on_provider_failure": "continue",
            // WG expects that a helper may compile software, and starts nobody unless 24 GB and an eighth
            // of the disk are free. On most family computers that is never.
            "resource_management": {
                "disk_warning_bytes": ROOM,
                "disk_pause_build_bytes": ROOM,
                "disk_hard_refuse_bytes": ROOM,
                "disk_resume_hysteresis_bytes": 0,
                "disk_warning_percent": 0.0,
                "disk_pause_build_percent": 0.0,
                "disk_hard_refuse_percent": 0.0,
                "disk_resume_hysteresis_percent": 0.0,
                "estimated_build_bytes": 0,
                "estimated_build_heavy_bytes": 0,
                "build_link_test_safety_bytes": 0,
                // Each time it also counts the files of the house.
                "disk_scan_interval_seconds": 600,
                "cargo_target_root": TO_COMPILE,
            },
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

/// What WG says about itself. `None` when it isn't running.
pub fn status(house: &House) -> Result<Option<Value>> {
    let said = house.wg(&["--json", "service", "status"])?;
    let status: Value = serde_json::from_str(&said).context("`wg service status` gave no JSON")?;
    Ok((status["status"] == "running" && is_there(house)?).then_some(status))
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
    let _alone = alone(house)?;
    start_alone(house)
}

/// Stop the service and everything that would bring it back.
pub fn stop(house: &House) -> Result<()> {
    let _alone = alone(house)?;
    stop_alone(house)
}

pub fn restart(house: &House) -> Result<()> {
    let _alone = alone(house)?;
    stop_alone(house)?;
    start_alone(house)
}

/// One after the other. The keeper starts WG when it sees it stopped, also in the middle of a restart,
/// and of two that start it at the same time WG refuses one.
fn alone(house: &House) -> Result<Option<File>> {
    lock(&house.state("engine.lock"), true)
}

fn start_alone(house: &House) -> Result<()> {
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
        let _ = std::fs::remove_dir_all(house.root.join(TO_COMPILE)); // nothing is in them, nobody compiles
    }
    house.wg(&["service", "start"])?;
    // Whoever starts the house may just have put right what work was waiting for.
    Reach::update(house, |r| r.next_try = None)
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

/// `wg service stop` refuses on a Mac: v0.2.0 identifies a process by its start time, which it can
/// only read on Linux. The service shuts down cleanly when its supervisor is asked to, so do that.
fn stop_alone(house: &House) -> Result<()> {
    if status(house)?.is_some() && house.wg(&["service", "stop"]).is_err() {
        stop_all(house, "service supervise")?;
    }
    stop_all(house, "service daemon")
}

#[cfg(test)]
mod tests {
    use super::*;
    use worksgood::disk_sentinel::{
        DiskLevel, MountSpace, assess_mounts, assess_projected_build, target_cache_root,
    };
    use worksgood::project_config::validate_project_payload;

    #[test]
    fn wg_accepts_the_settings_and_they_keep_what_the_household_chose() {
        let dir = tempfile::tempdir().unwrap();
        let own = "[dispatcher]\nmodel = \"claude:sonnet\"\nmax_agents = 2\n\
                   [auth]\nclaude_code_oauth_token = \"secret\"\n";
        let made = |own: &str| {
            std::fs::write(dir.path().join("config.toml"), own).unwrap();
            let own = Config::load(dir.path()).unwrap();
            for_wg(&own, &Brain::of(&own, dir.path()).unwrap()).unwrap()
        };
        let at_home = made(&format!(
            "{own}[models.default]\nmodel = \"claude:ollama:qwen3\"\n"
        ));
        assert!(at_home.contains("max_agents = 1\n"), "{at_home}");
        let made = made(own);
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
    fn a_nearly_full_disk_is_no_reason_to_stop() {
        let dir = tempfile::tempdir().unwrap();
        let own = Config::load(dir.path()).unwrap();
        let made = for_wg(&own, &Brain::of(&own, dir.path()).unwrap()).unwrap();
        let cfg = toml::from_str::<Config>(&made).unwrap();
        let cfg = cfg.coordinator.resource_management;
        let starts = |free_bytes| {
            let total_bytes = 1_000 * ROOM;
            let disk = [MountSpace {
                path: "/".into(),
                mount_id: "1".into(),
                total_bytes,
                free_bytes,
                free_percent: 100.0 * free_bytes as f64 / total_bytes as f64,
                probes: vec![],
            }];
            let (level, _) = assess_mounts(&disk, &cfg, Some(DiskLevel::HardRefuse));
            level == DiskLevel::Healthy && assess_projected_build(&disk, &cfg, 0, 0).allowed
        };
        assert!(starts(2 * ROOM) && !starts(ROOM));
    }

    #[test]
    fn what_wg_keeps_about_its_helpers_goes_with_the_house() {
        let dir = tempfile::tempdir().unwrap();
        let own = Config::load(dir.path()).unwrap();
        let made = for_wg(&own, &Brain::of(&own, dir.path()).unwrap()).unwrap();
        let cfg = toml::from_str::<Config>(&made).unwrap();
        let cfg = cfg.coordinator.resource_management;
        let kept = target_cache_root(&dir.path().join(".wg"), &cfg);
        assert_eq!(kept, dir.path().join(TO_COMPILE));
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
