//! The commands that run the house. See [`crate::house`].

use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};
use chrono::{Local, Utc};
use serde_json::json;

use crate::cli::{Commands, EngineCommands, JobsCommands, KeeperCommands};
use crate::graph::{TaskChoice, choice_tag};
use crate::house::claude::Reach;
use crate::house::jobs::{self, Jobs};
use crate::house::tasks::{self, NewTask};
use crate::house::{House, brain, claude, engine, helper, keeper, people};

pub fn run(wg_dir: &Path, command: Commands, as_json: bool) -> Result<()> {
    let house = House::new(wg_dir)?;
    match command {
        Commands::Add {
            title,
            id,
            details,
            mut after,
            mut tag,
            assign,
            model,
            timeout,
            confirm,
            choice,
            hold,
        } => {
            let mut choices: Vec<_> = choice.iter().map(|c| parse_choice(c)).collect();
            if confirm {
                choices.extend(TaskChoice::confirmation_pair());
            }
            tag.extend(choices.iter().map(choice_tag));
            let from = std::env::var("WG_TASK_ID").ok();
            let whose = assign.or_else(|| tasks::helper_for(&house, from.as_deref()));
            after.retain(|id| !id.trim().is_empty());
            tag.extend(from.map(|task| format!("{}{task}", tasks::FROM)));
            let task = NewTask {
                title,
                id,
                details,
                after,
                tags: tag,
                whose,
                model,
                timeout,
                ..NewTask::default()
            };
            tasks::check(&house, &task)?;
            let id = tasks::draft(&house, &task)?;
            if !hold {
                tasks::release(&house, &id)?;
            }
            println!("{id}");
        }
        Commands::Jobs { jobs, command } => {
            let jobs = Jobs::load(&house, &Jobs::file(&house, jobs.file))?;
            match command {
                None => print_jobs(&house, &jobs, as_json)?,
                Some(JobsCommands::Run { id }) => {
                    let tasks = jobs::run_now(&house, &jobs, jobs.find(&id)?, &Local::now())?;
                    println!("{}", tasks.join("\n"));
                }
                Some(JobsCommands::Pause { id }) => {
                    jobs::set_paused(&house, jobs.find(&id)?, true)?;
                }
                Some(JobsCommands::Resume { id }) => {
                    jobs::set_paused(&house, jobs.find(&id)?, false)?;
                }
                Some(JobsCommands::Exec { id }) => {
                    std::process::exit(jobs::exec(&house, &jobs, &id)?);
                }
            }
        }
        Commands::Keeper { command } => match command {
            KeeperCommands::Start { jobs, log } => {
                keeper::start(&house, &Jobs::file(&house, jobs.file), &log)?;
            }
            KeeperCommands::Stop => keeper::stop(&house)?,
            KeeperCommands::Run(jobs) => keeper::run(&house, &Jobs::file(&house, jobs.file))?,
            KeeperCommands::Watch(jobs) => keeper::watch(&house, &Jobs::file(&house, jobs.file))?,
            KeeperCommands::Status => {
                let (fine, text) = keeper::report(&house, Utc::now())?;
                println!("{text}");
                if !fine {
                    std::process::exit(1);
                }
            }
        },
        Commands::Engine { command } => match command {
            EngineCommands::Start => engine::start(&house)?,
            EngineCommands::Stop => engine::stop(&house)?,
            EngineCommands::Restart => engine::restart(&house)?,
        },
        Commands::Helper { claude } => std::process::exit(helper::run(&house, &claude)?),
        Commands::Claude { arguments } => {
            brain(&house.wg)?;
            return Err(Command::new(claude::program()).args(arguments).exec())
                .context("could not start claude");
        }
        Commands::TryModel => {
            let brain = brain(&house.wg)?;
            brain.try_it()?;
            if Reach::read(&house)?.trouble.is_some() {
                Reach::update(&house, Reach::works)?;
            }
            println!("{} works, with the model {}.", brain.name, brain.model);
        }
        Commands::TryRouter { message } => println!(
            "{}",
            crate::casa::router::try_router(&house.root, message.as_deref())?
        ),
        Commands::Sessions => print_sessions(&house)?,
        Commands::TellOwner { text } => people::tell_owner(&house, &text)?,
        Commands::Telegram { .. } | Commands::Feedback { .. } => bail!("not a house command"),
    }
    Ok(())
}

fn parse_choice(text: &str) -> TaskChoice {
    let (key, label) = text.split_once('=').unwrap_or(("", text));
    TaskChoice::new(key, label)
}

fn print_jobs(house: &House, jobs: &Jobs, as_json: bool) -> Result<()> {
    let list = jobs::list(house, jobs, &Local::now())?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&list)?);
        return Ok(());
    }
    for job in list {
        let text = |key: &str| job[key].as_str().unwrap_or_default().to_string();
        let days = job["weekdays"].as_array().into_iter().flatten();
        let days: Vec<_> = days.filter_map(|d| d.as_str()).collect();
        let when = if days.is_empty() {
            "every day".into()
        } else {
            days.join(", ")
        };
        let state = if job["off"] == true {
            "switched off in household.toml".into()
        } else if job["paused"] == true {
            "on hold".into()
        } else {
            text("last_run")
        };
        println!(
            "{:20} {when} at {}  {state}  {}",
            text("id"),
            text("time_local"),
            text("title")
        );
        if !text("failure_reason").is_empty() {
            println!("{:20} {}", "", text("failure_reason"));
        }
    }
    Ok(())
}

/// `wg session list --json` leaves out which helper a session belongs to.
fn print_sessions(house: &House) -> Result<()> {
    let sessions = worksgood::chat_sessions::list(&house.wg)?;
    let rows: Vec<_> = sessions
        .into_iter()
        .map(|(uuid, meta)| {
            let mut row = json!(meta);
            row["uuid"] = json!(uuid);
            row["agent_id"] = json!(meta.agent_id);
            row
        })
        .collect();
    println!("{}", serde_json::to_string_pretty(&rows)?);
    Ok(())
}
