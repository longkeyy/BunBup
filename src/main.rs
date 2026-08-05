use std::path::PathBuf;

use anyhow::Result;
use bunbup::cli::{Cli, Command, DaemonCommand, ModelCommand};
use bunbup::{commands, config::ProjectContext, daemon, install};
use clap::Parser;

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    match &cli.command {
        Command::Install { dir, force } => return install::install(dir.as_deref(), *force),
        Command::Uninstall { dir } => return install::uninstall(dir.as_deref()),
        _ => {}
    }

    let project_dir = cli.project.unwrap_or(std::env::current_dir()?);
    let context = ProjectContext::new(project_dir, cli.data_dir.map(PathBuf::from))?;

    match cli.command {
        Command::Install { .. } | Command::Uninstall { .. } => unreachable!(),
        Command::Init {
            sources,
            no_fulltext,
            no_vector,
            force,
        } => commands::init(&context, sources, no_fulltext, no_vector, force).await,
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
            limit,
            explain,
            json,
        } => commands::search(&context, query, mode, limit, explain, json).await,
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
    }
}
