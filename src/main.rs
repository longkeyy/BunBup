use std::path::PathBuf;

use anyhow::Result;
use bunbup::cli::{
    BodyEngineArg, Cli, Command, ConfigCommand, DaemonCommand, McpCommand, ModelCommand,
    ServerCommand,
};
use bunbup::{
    commands,
    config::{BodyEngine, ProjectContext},
    daemon, install,
};
use clap::Parser;

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    match &cli.command {
        Command::Install { dir, force } => return install::install(dir.as_deref(), *force),
        Command::Uninstall { dir } => return install::uninstall(dir.as_deref()),
        _ => {}
    }

    let shortcut_dir = match &cli.command {
        Command::Init { directory, .. } => directory.clone(),
        _ => None,
    };
    let project_dir = cli
        .project
        .or(shortcut_dir)
        .unwrap_or(std::env::current_dir()?);
    let context = ProjectContext::new(project_dir, cli.data_dir.map(PathBuf::from))?;

    match cli.command {
        Command::Install { .. } | Command::Uninstall { .. } => unreachable!(),
        Command::Init {
            directory,
            sources,
            body,
            body_engine,
            no_body_fallback,
            ocr,
            no_fulltext,
            vector,
            force,
        } => {
            let body_engine = match body_engine {
                BodyEngineArg::Xberg => BodyEngine::Xberg,
                BodyEngineArg::Anydoc => BodyEngine::Anydoc,
            };
            let sources = if sources.is_empty() {
                directory.into_iter().collect()
            } else {
                sources
            };
            commands::init(
                &context,
                commands::InitOptions {
                    sources,
                    body,
                    body_engine,
                    body_fallback: !no_body_fallback,
                    ocr,
                    no_fulltext,
                    vector,
                    force,
                },
            )
            .await
        }
        Command::Config { command } => match command {
            ConfigCommand::Show { json } => commands::config_show(&context, json),
            ConfigCommand::List { json } => commands::config_list(&context, json),
            ConfigCommand::Enable { capabilities } => {
                commands::config_capabilities(&context, &capabilities, true)
            }
            ConfigCommand::Disable { capabilities } => {
                commands::config_capabilities(&context, &capabilities, false)
            }
            ConfigCommand::Set { key, value } => {
                commands::config_set(&context, &key, value.as_deref())
            }
        },
        Command::Index {
            paths,
            progress,
            progress_interval,
        } => commands::index(&context, paths, progress, progress_interval).await,
        Command::Watch {
            interval,
            daemon: background,
            progress,
            progress_interval,
        } => {
            if background {
                daemon::start(&context)
            } else {
                commands::watch(&context, interval, progress, progress_interval).await
            }
        }
        Command::Daemon { command } => match command {
            DaemonCommand::Start => daemon::start(&context),
            DaemonCommand::Status { json } => daemon::status(&context, json),
            DaemonCommand::Stop { timeout, force } => daemon::stop(&context, timeout, force),
            DaemonCommand::Restart { timeout, force } => daemon::restart(&context, timeout, force),
            DaemonCommand::Run { instance_id } => daemon::run(&context, instance_id).await,
        },
        Command::Search {
            query,
            mode,
            body,
            no_body,
            limit,
            explain,
            json,
        } => {
            let body_override = if body {
                Some(true)
            } else if no_body {
                Some(false)
            } else {
                None
            };
            commands::search(&context, query, mode, body_override, limit, explain, json).await
        }
        Command::Grep {
            pattern,
            fixed,
            ignore_case,
            context: lines,
            limit,
            json,
        } => commands::grep(&context, pattern, fixed, ignore_case, lines, limit, json).await,
        Command::Status { json } => commands::status(&context, json).await,
        Command::Lint => commands::lint(&context).await,
        Command::Model { command } => match command {
            ModelCommand::Pull { llm } => commands::model_pull(&context, llm).await,
        },
        Command::Mcp { command } => match command {
            McpCommand::Stdio => bunbup::mcp::serve_stdio(context).await,
            McpCommand::Serve { bind, port, token } => {
                bunbup::mcp::serve_project(context, &bind, port, token).await
            }
        },
        Command::Server { command } => match command {
            ServerCommand::Add {
                directory,
                name,
                token,
                config,
            } => bunbup::mcp::registry_add(&config, directory, name, token).await,
            ServerCommand::List { config } => bunbup::mcp::registry_list(&config),
            ServerCommand::Remove { name, config } => bunbup::mcp::registry_remove(&config, &name),
            ServerCommand::Run { config, bind, port } => {
                bunbup::mcp::serve_registry(&config, bind, port).await
            }
            ServerCommand::Start => bunbup::mcp::system_service("start"),
            ServerCommand::Stop => bunbup::mcp::system_service("stop"),
            ServerCommand::Status => bunbup::mcp::system_service("status"),
        },
    }
}
