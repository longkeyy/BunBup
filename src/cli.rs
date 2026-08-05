use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};

#[derive(Debug, Parser)]
#[command(name = "bunbup", version, about = "Local-first hybrid file search")]
pub struct Cli {
    /// Project directory containing .bunbup and .data.
    #[arg(long, global = true)]
    pub project: Option<PathBuf>,

    /// Override the configured data directory.
    #[arg(long, global = true)]
    pub data_dir: Option<String>,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Copy this executable into a command directory.
    Install {
        /// Installation directory. Defaults to /usr/local/bin on macOS and Linux.
        #[arg(long, value_name = "DIR")]
        dir: Option<PathBuf>,
        /// Replace an existing BunBup executable.
        #[arg(long)]
        force: bool,
    },
    /// Remove BunBup from a command directory.
    Uninstall {
        /// Installation directory. Defaults to /usr/local/bin on macOS and Linux.
        #[arg(long, value_name = "DIR")]
        dir: Option<PathBuf>,
    },
    /// Create project configuration.
    Init {
        #[arg(long = "source")]
        sources: Vec<PathBuf>,
        /// Do not build a full-text index for extracted file content.
        #[arg(long)]
        no_fulltext: bool,
        /// Do not build identity or content vector indexes.
        #[arg(long)]
        no_vector: bool,
        #[arg(long)]
        force: bool,
    },
    /// Import new files and automatically update changed or removed files.
    Index {
        paths: Vec<PathBuf>,
        /// Progress output format.
        #[arg(long, value_enum, default_value_t = ProgressMode::Auto)]
        progress: ProgressMode,
        /// Seconds between progress heartbeats outside an interactive terminal.
        #[arg(long, default_value_t = 5, value_name = "SECONDS")]
        progress_interval: u64,
    },
    /// Continuously scan configured sources and incrementally update the index.
    Watch {
        /// Seconds between completed scans. Defaults to watch.interval_secs.
        #[arg(long, value_name = "SECONDS")]
        interval: Option<u64>,
        /// Start the project-level background daemon.
        #[arg(short = 'd', long, conflicts_with = "interval")]
        daemon: bool,
        /// Progress output format for foreground watch.
        #[arg(long, value_enum, default_value_t = ProgressMode::Auto)]
        progress: ProgressMode,
        /// Seconds between progress heartbeats outside an interactive terminal.
        #[arg(long, default_value_t = 5, value_name = "SECONDS")]
        progress_interval: u64,
    },
    /// Manage the project-level background index watcher.
    Daemon {
        #[command(subcommand)]
        command: DaemonCommand,
    },
    /// Search metadata, full text, grep cache and semantic vectors.
    Search {
        query: String,
        #[arg(long, value_enum, default_value_t = SearchMode::Hybrid)]
        mode: SearchMode,
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
        #[arg(long)]
        explain: bool,
        #[arg(long)]
        json: bool,
    },
    /// Search extracted text with literal or regular-expression matching.
    Grep {
        pattern: String,
        #[arg(short = 'F', long)]
        fixed: bool,
        #[arg(short = 'i', long)]
        ignore_case: bool,
        #[arg(short = 'C', long, default_value_t = 1)]
        context: usize,
        #[arg(short = 'n', long, default_value_t = 50)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
    /// Show active generation and index counts.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Validate configuration, cache files and index invariants.
    Lint,
    /// Manage local models.
    Model {
        #[command(subcommand)]
        command: ModelCommand,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum SearchMode {
    Hybrid,
    Meta,
    Fulltext,
    Grep,
    Semantic,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ProgressMode {
    /// Dynamic output in a terminal, heartbeat logs when redirected.
    Auto,
    /// Always render a dynamic progress line.
    Always,
    /// Persist progress without printing it.
    Never,
    /// Emit newline-delimited JSON progress events to stderr.
    Json,
}

#[derive(Debug, Subcommand)]
pub enum DaemonCommand {
    /// Start a detached watcher for this project.
    Start,
    /// Show daemon and current indexing state without opening SurrealDB.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Gracefully stop the project daemon.
    Stop {
        /// Seconds to wait before reporting a timeout.
        #[arg(long, default_value_t = 60)]
        timeout: u64,
        /// Send SIGKILL after the graceful timeout.
        #[arg(long)]
        force: bool,
    },
    /// Gracefully stop and start the project daemon.
    Restart {
        /// Seconds to wait for the old daemon to stop.
        #[arg(long, default_value_t = 60)]
        timeout: u64,
        /// Send SIGKILL after the graceful timeout.
        #[arg(long)]
        force: bool,
    },
    /// Internal detached daemon entrypoint.
    #[command(hide = true)]
    Run {
        #[arg(long, hide = true)]
        instance_id: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum ModelCommand {
    /// Download and verify a configured model.
    Pull {
        /// Pull the configured Ollama LLM instead of the embedding model.
        #[arg(long)]
        llm: bool,
    },
}
