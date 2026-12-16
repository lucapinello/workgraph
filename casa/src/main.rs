use anyhow::Result;
use casa_wg::{casa, cli::*, commands};
use clap::Parser;

fn main() -> Result<()> {
    let cli = Cli::parse();
    let workgraph_dir = worksgood::workgraph_dir::resolve_workgraph_dir(
        cli.dir.clone(),
        std::env::var_os("WG_DIR").map(std::path::PathBuf::from),
        std::env::current_dir().ok(),
        dirs::home_dir(),
    );
    let workgraph_dir = workgraph_dir.canonicalize().unwrap_or(workgraph_dir);
    // SAFETY: nothing has started a thread yet.
    unsafe { casa_wg::house::settle_in(&workgraph_dir) };
    match cli.command {
        Commands::Feedback { command } => match command {
            FeedbackCommands::Ask {
                dish,
                today,
                force,
                dry_run,
                send,
            } => commands::feedback::run_ask(
                &workgraph_dir,
                dish.as_deref(),
                today.as_deref(),
                force,
                dry_run,
                cli.json,
                send,
            ),
            FeedbackCommands::Record {
                rater,
                reply,
                dish,
                today,
            } => commands::feedback::run_record(
                &workgraph_dir,
                &rater,
                &reply,
                dish.as_deref(),
                today.as_deref(),
                cli.json,
            ),
            FeedbackCommands::Summary { session } => {
                commands::feedback::run_summary(&workgraph_dir, session, cli.json)
            }
        },
        Commands::Telegram { command } => match command {
            TelegramCommands::Listen { chat_id } => {
                commands::telegram::run_listen(&workgraph_dir, chat_id.as_deref())
            }
            TelegramCommands::Send {
                message,
                chat_id,
                persona,
                dry_run,
            } => commands::telegram::run_send(
                chat_id.as_deref(),
                &message,
                dry_run,
                persona.as_deref(),
            ),
            TelegramCommands::Status => commands::telegram::run_status(cli.json),
            TelegramCommands::Health { quiet } => {
                // Exit code IS the contract (a supervisor branches on it), so a
                // deaf listener must not exit 0 just because we printed about it.
                match commands::telegram::run_health(&workgraph_dir, cli.json, quiet) {
                    Ok(true) => Ok(()),
                    Ok(false) => std::process::exit(1),
                    Err(e) => Err(e),
                }
            }
            TelegramCommands::Poll { timeout, chat_id } => {
                commands::telegram::run_poll(chat_id.as_deref(), timeout)
            }
            TelegramCommands::Ask {
                message,
                timeout,
                interval,
                chat_id,
                task_id,
            } => commands::telegram::run_ask(
                &message,
                chat_id.as_deref(),
                timeout,
                interval,
                task_id.as_deref(),
            ),
            TelegramCommands::ListBots => commands::telegram::run_list_bots(cli.json),
            TelegramCommands::Standup { chat_id, dry_run } => {
                commands::telegram::run_standup(&workgraph_dir, chat_id.as_deref(), dry_run)
            }
            TelegramCommands::Route {
                message,
                reply_to_bot,
                chat_type,
                chat_id,
            } => casa::one_shot_answers::run_route(
                &workgraph_dir,
                &message,
                reply_to_bot.as_deref(),
                &chat_type,
                &chat_id,
                cli.json,
            ),
            TelegramCommands::Elect {
                message,
                reply_to_bot,
                chat_type,
                chat_id,
                humans,
            } => casa::elect::run_elect(
                &workgraph_dir,
                &message,
                reply_to_bot.as_deref(),
                &chat_type,
                &chat_id,
                humans,
                cli.json,
            ),
            TelegramCommands::ResolveSender { update } => {
                commands::telegram::run_resolve_sender(&workgraph_dir, &update, cli.json)
            }
            TelegramCommands::RegisterCommands => {
                casa::one_shot_answers::run_register_commands(cli.json)
            }
            TelegramCommands::Command { name, today } => casa::one_shot_answers::run_command(
                &workgraph_dir,
                &name,
                today.as_deref(),
                cli.json,
            ),
            TelegramCommands::Conversation {
                channel,
                chat,
                sender,
                message,
                group,
                session_reply,
                composed_reply,
                compose,
                compose_error,
            } => casa::dryruns::run_conversation_dryrun(
                &workgraph_dir,
                &channel,
                &chat,
                &sender,
                &message,
                group,
                session_reply.as_deref(),
                composed_reply.as_deref(),
                compose,
                compose_error,
                cli.json,
            ),
            TelegramCommands::Voice {
                file,
                mime,
                lang,
                gateway,
                stub_ok,
                stub_reason,
            } => casa::dryruns::run_voice_dryrun(
                &file,
                &mime,
                &lang,
                gateway.as_deref(),
                stub_ok.as_deref(),
                stub_reason.as_deref(),
                cli.json,
            ),
            TelegramCommands::Remind {
                list,
                dry_run,
                add,
                recipient,
                ask,
                asker,
                now,
            } => casa::remind::run_remind(
                &workgraph_dir,
                list,
                dry_run,
                add.as_deref(),
                recipient.as_deref(),
                ask.as_deref(),
                asker.as_deref(),
                now.as_deref(),
                cli.json,
            ),
            TelegramCommands::Lifecycle {
                task_id,
                dry_run,
                now,
                mock_send,
            } => casa::lifecycle::run_lifecycle(
                &workgraph_dir,
                task_id.as_deref(),
                dry_run,
                now.as_deref(),
                cli.json,
                mock_send,
            ),
            TelegramCommands::Digest {
                dry_run,
                now,
                mock_send,
            } => casa::digest::run_digest(
                &workgraph_dir,
                dry_run,
                now.as_deref(),
                cli.json,
                mock_send,
            ),
            TelegramCommands::WeekStart {
                message,
                root,
                now,
                apply,
                turn_id,
                attempt_id,
                dry_run: _,
            } => {
                // Same transport as the live web turn: the gateway's occurrence
                // id arrives on WG_TURN_ID unless the caller passed it here, and
                // the canonical attempt id for this delivery of that occurrence
                // rides alongside it on WG_ATTEMPT_ID. Both are opaque to the
                // engine; only their equality matters.
                let turn_id = turn_id.or_else(|| {
                    std::env::var("WG_TURN_ID")
                        .ok()
                        .filter(|s| !s.trim().is_empty())
                });
                let attempt_id = attempt_id.or_else(|| {
                    std::env::var("WG_ATTEMPT_ID")
                        .ok()
                        .filter(|s| !s.trim().is_empty())
                });
                casa::plan_edits::run_week_start(
                    &workgraph_dir,
                    &message,
                    root.as_deref(),
                    now.as_deref(),
                    apply,
                    turn_id.as_deref(),
                    attempt_id.as_deref(),
                    cli.json,
                )
            }
            TelegramCommands::Shopping {
                text,
                root,
                today,
                now,
                calendar_owner,
                apply,
                dry_run: _,
            } => casa::plan_edits::run_shopping_language(
                &text,
                root.as_deref(),
                today.as_deref(),
                now.as_deref(),
                calendar_owner.as_deref(),
                apply,
                cli.json,
            ),
            TelegramCommands::Parity {
                reply_text,
                human,
                dry_run,
            } => {
                casa::one_shot_answers::run_parity(&reply_text, human.as_deref(), dry_run, cli.json)
            }
            TelegramCommands::Capability {
                text,
                root,
                dry_run,
            } => casa::one_shot_answers::run_capability(&text, root.as_deref(), dry_run, cli.json),
            TelegramCommands::Owner {
                ask,
                persona,
                root,
                dry_run,
            } => casa::one_shot_answers::run_owner(
                &ask,
                persona.as_deref(),
                root.as_deref(),
                dry_run,
                cli.json,
            ),
            TelegramCommands::FeedWrite {
                root,
                kind,
                sender,
                agent_id,
                text,
                src_id,
                turn_id,
                reply_phase,
                non_relay_type,
                message_id,
                bot_id,
            } => casa::feed_write::run_feed_write(
                &root,
                &kind,
                sender.as_deref(),
                agent_id.as_deref(),
                &text,
                src_id.as_deref(),
                turn_id.as_deref(),
                reply_phase.as_deref(),
                non_relay_type.as_deref(),
                message_id.as_deref(),
                bot_id.as_deref(),
            ),
            TelegramCommands::Classify {
                channel,
                sender,
                message,
            } => commands::telegram::run_classify(
                &workgraph_dir,
                &channel,
                &sender,
                &message,
                cli.json,
            ),
            TelegramCommands::Discuss { message } => {
                casa::dryruns::run_discuss(&workgraph_dir, &message, cli.json)
            }
            TelegramCommands::Decide { update } => {
                commands::telegram::run_decide(&workgraph_dir, &update, cli.json)
            }
            TelegramCommands::ComposePrompt {
                message,
                agent,
                session,
            } => casa::dryruns::run_compose_prompt(
                &workgraph_dir,
                &message,
                agent.as_deref(),
                session.as_deref(),
                cli.json,
            ),
            TelegramCommands::WebInbound {
                sender,
                message,
                chat_id,
                default_owner,
                no_default_owner,
                owner,
                dry_run,
            } => {
                // The gateway sends the pin as the explicit `--owner` flag so
                // older engines reject the new default-contact CLI contract
                // instead of silently misrouting it. `WG_OWNER_PIN` remains the
                // transition/manual compatibility transport; the explicit flag
                // wins when both are present (task owner-pin-engine).
                let owner_pin = owner.or_else(|| {
                    std::env::var("WG_OWNER_PIN")
                        .ok()
                        .filter(|s| !s.trim().is_empty())
                });
                // The gateway creates one opaque occurrence id per accepted web
                // turn. A true dispatcher refire preserves it; a later turn gets
                // a new id even when the household repeats the same words.
                let turn_id = std::env::var("WG_TURN_ID")
                    .ok()
                    .filter(|s| !s.trim().is_empty());
                // …and one canonical attempt id per DELIVERY of that occurrence.
                // Dedupe keys on the pair, so a refire (same attempt) is
                // suppressed while a gateway self-heal retry (new attempt on the
                // same turn) is answered instead of dropped as already-answered.
                let attempt_id = std::env::var("WG_ATTEMPT_ID")
                    .ok()
                    .filter(|s| !s.trim().is_empty());
                // Clap requires exactly one side of this choice. Keep the
                // command-layer API unrepresentable in an ambiguous state.
                let default_owner = match (default_owner.as_deref(), no_default_owner) {
                    (Some(owner), false) => commands::telegram::WebDefaultOwner::Designated(owner),
                    (None, true) => commands::telegram::WebDefaultOwner::NoneDesignated,
                    _ => unreachable!("clap enforces the web-inbound default-owner choice"),
                };
                commands::telegram::run_web_inbound(
                    &workgraph_dir,
                    &sender,
                    &message,
                    chat_id.as_deref(),
                    default_owner,
                    owner_pin.as_deref(),
                    turn_id.as_deref(),
                    attempt_id.as_deref(),
                    dry_run,
                    cli.json,
                )
            }
            TelegramCommands::PhotoPlan {
                update,
                reply,
                list,
            } => casa::telegram_photo::run_photo_plan(
                &workgraph_dir,
                &update,
                reply.as_deref(),
                list.as_deref(),
                cli.json,
            ),
            TelegramCommands::PhotoReplay {
                update,
                reply,
                list,
                mock_image,
                mock_mutation_log,
                mock_send_log,
                fail_send,
            } => casa::telegram_photo::run_photo_replay(
                &workgraph_dir,
                &update,
                &reply,
                &list,
                &mock_image,
                &mock_mutation_log,
                &mock_send_log,
                fail_send,
                cli.json,
            ),
        },
        command => commands::house::run(&workgraph_dir, command, cli.json),
    }
}
