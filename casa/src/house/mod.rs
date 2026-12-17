//! What keeps one family's house running on top of stock WG.
//!
//! WG owns the task graph and runs the tasks. This module owns what WG has no notion of: work that
//! recurs, a helper that loses its connection half-way, and the one person who can fix a sign-in.
//!
//! It reads the graph through WG's library and changes it only through the `wg` command, so it
//! depends on nothing but WG's public surface.

pub mod again;
pub mod brain;
pub mod claude;
pub mod engine;
pub mod helper;
pub mod household;
pub mod jobs;
pub mod keeper;
pub mod people;
pub mod questions;
pub mod tasks;
pub mod website;
pub mod wording;

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use serde::{Serialize, de::DeserializeOwned};
use worksgood::config::Config;
use worksgood::graph::WorkGraph;

/// Where one house lives, and the `wg` it runs on.
#[derive(Debug, Clone)]
pub struct House {
    /// The `.wg` directory.
    pub wg: PathBuf,
    /// The house folder: where `plans/`, `.casa/` and `household.toml` are.
    pub root: PathBuf,
    /// The stock `wg` program.
    pub program: PathBuf,
}

impl House {
    pub fn new(wg: &Path) -> Result<Self> {
        let wg = wg
            .canonicalize()
            .with_context(|| format!("no house here: {} does not exist", wg.display()))?;
        let root = wg.parent().context("the .wg folder has no parent")?.into();
        let program = std::env::var_os("CASA_ENGINE").map_or_else(|| "wg".into(), PathBuf::from);
        Ok(Self { wg, root, program })
    }

    /// One of the layer's own state files.
    pub fn state(&self, name: &str) -> PathBuf {
        self.wg.join("casa").join(name)
    }

    /// Refuse to run a house whose task list comes from an older Casa.
    ///
    /// That one kept its regular jobs there, and everything that was never finished. Started on such
    /// a list, Casa would do all of it at once and ask the family every question again.
    pub fn check_moved_in(&self) -> Result<()> {
        let mark = self.state("moved-in");
        if mark.exists() {
            return Ok(());
        }
        // The ones with a dot are WG's own; a new house has some before it does anything.
        let empty = self.graph()?.tasks().all(|t| t.id.starts_with('.'));
        ensure!(
            empty,
            "this house still has the task list of an older Casa; run `casa migrate` once"
        );
        std::fs::create_dir_all(self.wg.join("casa"))?;
        Ok(std::fs::write(mark, "")?)
    }

    /// Run one `wg` command in this house and return what it printed.
    pub fn wg(&self, args: &[&str]) -> Result<String> {
        let mut command = Command::new(&self.program);
        command
            .arg("--dir")
            .arg(&self.wg)
            .args(args)
            .current_dir(&self.root);
        let name = format!("`wg {}`", args.first().unwrap_or(&""));
        let (exit, out, err) =
            run_within(&mut command, ONE_COMMAND).with_context(|| name.clone())?;
        if exit != Some(0) {
            bail!(
                "{name} failed: {}",
                err.trim().lines().last().unwrap_or("no message")
            );
        }
        Ok(out)
    }

    /// The task list.
    pub fn graph(&self) -> Result<WorkGraph> {
        Ok(worksgood::parser::load_graph(self.wg.join("graph.jsonl"))?)
    }
}

/// The household's own settings, in `.wg/config.toml`. WG's `load_merged` would give back the ones
/// that Casa wrote for WG (see [`engine`]).
pub fn settings(wg: &Path) -> Result<Config> {
    Config::load(wg).context("the settings in .wg/config.toml")
}

/// What the helpers of this house think with.
pub fn brain(wg: &Path) -> Result<brain::Brain> {
    brain::Brain::of(&settings(wg)?, wg)
}

/// Let this process, and everything it starts, find the files, the programs, the clock and the model
/// of this house.
///
/// The bots' settings are looked for from the folder we are in, so that has to be the house folder
/// wherever the command was typed.
///
/// Casa is often started by the system, with next to nothing on the `PATH`, while `claude` lives in
/// somebody's home. A server is often set to another clock than the family's.
///
/// Claude runs in its safe mode. Otherwise every helper gets what the owner set up for themselves,
/// such as their mail and their files, and reads the notes for developers in the code folder. And it
/// is nobody's session, even if somebody started the house while talking to Claude.
///
/// `chat`: see [`brain::Brain::settle_in`].
///
/// # Safety
/// It changes the environment, so it must run before the process starts a second thread.
pub unsafe fn settle_in(wg: &Path, chat: bool) {
    if let Some(root) = wg.parent().filter(|_| wg.join("graph.jsonl").exists()) {
        let _ = std::env::set_current_dir(root);
    }
    let folder = |file: PathBuf| {
        file.parent()
            .filter(|p| p.is_absolute())
            .map(Path::to_path_buf)
    };
    let chosen = |name| std::env::var_os(name).map(PathBuf::from).and_then(folder);
    let home = |place| dirs::home_dir().map(|home| home.join(place));
    let now = std::env::var_os("PATH").unwrap_or_default();

    let mut path = vec![
        chosen("CASA_ENGINE"),
        std::env::current_exe().ok().and_then(folder),
    ];
    path.push(chosen("CASA_CLAUDE_BIN"));
    path.extend(std::env::split_paths(&now).map(Some));
    path.extend([home(".local/bin"), home(".claude/local")]);
    path.extend(["/opt/homebrew/bin", "/usr/local/bin"].map(|p| Some(p.into())));
    let mut seen = HashSet::new();
    let path = path
        .into_iter()
        .flatten()
        .filter(|p| seen.insert(p.clone()));
    let path = std::env::join_paths(path).unwrap_or(now);

    let clock = wg.parent().and_then(household::time_zone);
    // SAFETY: the caller promises that no other thread is running.
    unsafe {
        std::env::set_var("PATH", path);
        std::env::set_var("CLAUDE_CODE_SAFE_MODE", "1");
        for session in [
            "CLAUDECODE",
            "CLAUDE_CODE_ENTRYPOINT",
            "CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST",
            "CLAUDE_CODE_SDK_HAS_OAUTH_REFRESH",
        ] {
            std::env::remove_var(session);
        }
        if let Some(clock) = clock {
            std::env::set_var("TZ", clock);
        }
        // Without one, WG is not started, and `engine::start` says why.
        if let Ok(brain) = brain(wg) {
            brain.settle_in(chat);
        }
    }
}

/// The programs of this house that are running now, by what they were started to do, such as
/// "service daemon". Their command line names the house, so nobody else's is ever among them.
pub(crate) fn running(house: &House, role: &str) -> Result<Vec<libc::pid_t>> {
    let mut ps = Command::new("ps");
    let (_, all, _) = run_within(
        ps.args(["-axww", "-o", "pid=,ucomm=,command="]),
        ONE_COMMAND,
    )?;
    let ours = format!("--dir {} {role}", house.wg.display());
    let pid = |line: &str| {
        let mut words = line.split_whitespace();
        let (pid, name) = (words.next()?, words.next()?);
        // A shell that mentions such a command is not the command.
        let is_one = matches!(name, "wg" | "casa-wg") && line.contains(&ours);
        is_one.then(|| pid.parse().ok())?
    };
    Ok(all.lines().filter_map(pid).collect())
}

/// Ask them to stop, and wait until they have.
pub(crate) fn stop_all(house: &House, role: &str) -> Result<()> {
    for pid in running(house, role)? {
        // SAFETY: plain kill(2) on a process that was just found to be this house's own.
        unsafe { libc::kill(pid, libc::SIGTERM) };
    }
    for _ in 0..60 {
        if running(house, role)?.is_empty() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    bail!("`{role}` was asked to stop and is still running")
}

/// Far more than any `wg` command needs. The keeper must not hang because one of them does.
pub(crate) const ONE_COMMAND: Duration = Duration::from_secs(120);

/// Run a command to its end, or stop it at the limit. Returns its exit code, output and errors.
pub(crate) fn run_within(
    command: &mut Command,
    limit: Duration,
) -> Result<(Option<i32>, String, String)> {
    tell_within(command, "", limit)
}

/// The same for a command that reads `input`.
pub(crate) fn tell_within(
    command: &mut Command,
    input: &str,
    limit: Duration,
) -> Result<(Option<i32>, String, String)> {
    fn drain(from: impl Read + Send + 'static) -> JoinHandle<String> {
        std::thread::spawn(move || {
            let mut bytes = vec![];
            let _ = BufReader::new(from).read_to_end(&mut bytes);
            String::from_utf8_lossy(&bytes).into_owned()
        })
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("could not be started")?;
    let mut to = child.stdin.take().context("no input")?;
    let input = input.to_string();
    // On its own, because the command may say something before it has read everything.
    std::thread::spawn(move || to.write_all(input.as_bytes()));
    let out = drain(child.stdout.take().context("no output")?);
    let err = drain(child.stderr.take().context("no error output")?);
    let until = Instant::now() + limit;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() > until {
            child.kill()?;
            child.wait()?;
            bail!("did not finish within {limit:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let text = |t: JoinHandle<String>| t.join().unwrap_or_default();
    Ok((status.code(), text(out), text(err)))
}

/// Read a state file. A missing file is a fresh start; an unreadable one is an error, because
/// treating it as empty would forget what already reached the family.
pub fn read_state<T: Default + DeserializeOwned>(path: &Path) -> Result<T> {
    match std::fs::read_to_string(path) {
        Ok(s) => {
            serde_json::from_str(&s).with_context(|| format!("{} is not readable", path.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(e).with_context(|| format!("could not read {}", path.display())),
    }
}

/// Change a state file while no other process can.
pub fn update_state<T, R>(path: &Path, change: impl FnOnce(&mut T) -> R) -> Result<R>
where
    T: Default + Serialize + DeserializeOwned,
{
    let _held = lock(&path.with_extension("lock"), true)?.context("state lock was not taken")?;
    let mut state: T = read_state(path)?;
    let result = change(&mut state);
    worksgood::atomic_file::write_atomic(path, serde_json::to_string_pretty(&state)?)
        .with_context(|| format!("could not write {}", path.display()))?;
    Ok(result)
}

/// Take an exclusive lock, released when the returned file is dropped or the process dies.
/// `None` means somebody else holds it and `wait` was false.
pub fn lock(path: &Path, wait: bool) -> Result<Option<File>> {
    use std::os::fd::AsRawFd;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .with_context(|| format!("could not open {}", path.display()))?;
    let how = libc::LOCK_EX | if wait { 0 } else { libc::LOCK_NB };
    // SAFETY: `file` owns a valid descriptor for the duration of the call.
    if unsafe { libc::flock(file.as_raw_fd(), how) } == 0 {
        return Ok(Some(file));
    }
    let err = std::io::Error::last_os_error();
    if err.kind() == std::io::ErrorKind::WouldBlock {
        return Ok(None);
    }
    Err(err).with_context(|| format!("could not lock {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn state_survives_and_an_unreadable_file_is_never_taken_for_an_empty_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("casa/x.json");
        update_state(&path, |s: &mut BTreeMap<String, u32>| {
            s.insert("a".into(), 1)
        })
        .unwrap();
        update_state(&path, |s: &mut BTreeMap<String, u32>| {
            s.insert("b".into(), 2)
        })
        .unwrap();
        assert_eq!(read_state::<BTreeMap<String, u32>>(&path).unwrap().len(), 2);

        std::fs::write(&path, "{ half a fi").unwrap();
        assert!(read_state::<BTreeMap<String, u32>>(&path).is_err());
        assert!(update_state(&path, |s: &mut BTreeMap<String, u32>| s.clear()).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ half a fi");
    }

    #[test]
    fn a_new_house_moves_in_by_itself_and_an_older_one_must_be_moved() {
        let dir = tempfile::tempdir().unwrap();
        let wg = dir.path().join(".wg");
        std::fs::create_dir(&wg).unwrap();
        let house = House::new(&wg).unwrap();
        let task = r#"{"kind":"task","id":"a","title":"A","status":"waiting"}"#;
        std::fs::write(wg.join("graph.jsonl"), format!("{task}\n")).unwrap();
        assert!(house.check_moved_in().is_err());
        std::fs::write(
            wg.join("graph.jsonl"),
            task.replace("\"a\"", "\".user-a\"") + "\n",
        )
        .unwrap();
        house.check_moved_in().unwrap();
        std::fs::write(wg.join("graph.jsonl"), format!("{task}\n")).unwrap();
        house.check_moved_in().unwrap();
    }

    #[test]
    fn a_command_that_hangs_is_stopped() {
        let sh = |script: &str, ms| {
            let mut c = Command::new("sh");
            run_within(c.args(["-c", script]), Duration::from_millis(ms))
        };
        let (exit, out, err) = sh("echo out; echo err >&2; exit 3", 20_000).unwrap();
        assert_eq!(
            (exit, out.as_str(), err.as_str()),
            (Some(3), "out\n", "err\n")
        );
        let long = "x".repeat(1_000_000);
        let heard = tell_within(&mut Command::new("cat"), &long, Duration::from_secs(20));
        assert_eq!(heard.unwrap().1, long);
        let began = Instant::now();
        assert!(sh("exec sleep 30", 100).is_err());
        assert!(began.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn only_one_holder_at_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("one.lock");
        let held = lock(&path, false).unwrap();
        assert!(held.is_some());
        assert!(lock(&path, false).unwrap().is_none());
        drop(held);
        // It may take a moment: a program that another test is just starting has a copy of it.
        assert!(lock(&path, true).unwrap().is_some());
    }
}
