use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};

#[derive(Debug, Parser)]
#[command(name = "bunbup", version, about = "Local-first hybrid file search")]
pub struct Cli {
    /// Project directory containing .bunbup and .data.
    #[arg(short = 'p', long, global = true)]
    pub project: Option<PathBuf>,

    /// Override the configured data directory.
    #[arg(short = 'D', long, global = true)]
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
        /// Use this directory as both project and source (shortcut form).
        #[arg(value_name = "DIRECTORY")]
        directory: Option<PathBuf>,
        #[arg(short = 's', long = "source")]
        sources: Vec<PathBuf>,
        /// Extract and index file bodies with the configured primary engine.
        #[arg(long)]
        body: bool,
        /// Primary body extraction engine.
        #[arg(long, value_enum, default_value_t = BodyEngineArg::Xberg, requires = "body")]
        body_engine: BodyEngineArg,
        /// Do not fall back to the other body extraction engine.
        #[arg(long, requires = "body")]
        no_body_fallback: bool,
        /// Enable OCR for body extraction (languages default to chi_sim and eng).
        #[arg(long, requires = "body")]
        ocr: bool,
        /// Disable default name, directory, metadata and optional body full-text indexes.
        #[arg(long)]
        no_fulltext: bool,
        /// Build and search identity vectors.
        #[arg(long)]
        vector: bool,
        #[arg(long)]
        force: bool,
    },
    /// View or change persistent indexing and retrieval configuration.
    #[command(
        after_help = "Start with `bunbup config list` to see every supported key, current value and alias.\n\nExamples:\n  bunbup config list\n  bunbup config set index.extraction_workers 8\n  bunbup config set index.extraction_workers=8\n  bunbup config enable index.fulltext.name"
    )]
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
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
        /// Include grep, full-text and content-semantic lanes in this query.
        #[arg(long, conflicts_with = "no_body")]
        body: bool,
        /// Exclude body lanes even when search.body_enabled is true.
        #[arg(long, conflicts_with = "body")]
        no_body: bool,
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
    /// Serve one project over MCP (stdio, SSE or Streamable HTTP).
    Mcp {
        #[command(subcommand)]
        command: McpCommand,
    },
    /// Manage the central multi-index MCP service.
    #[command(alias = "srv")]
    Server {
        #[command(subcommand)]
        command: ServerCommand,
    },
}

#[derive(Debug, Subcommand)]
pub enum McpCommand {
    /// Run MCP over stdin/stdout.
    Stdio,
    /// Serve Streamable HTTP at /mcp and legacy SSE at /sse.
    Serve {
        #[arg(short = 'b', long, default_value = "127.0.0.1")]
        bind: String,
        /// Fixed port. Omit to reuse the saved port or select from 10604.
        #[arg(short = 'P', long)]
        port: Option<u16>,
        #[arg(short = 't', long)]
        token: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum ServerCommand {
    /// Add a project to the central registry; initializes it when needed.
    Add {
        directory: PathBuf,
        #[arg(short = 'n', long)]
        name: Option<String>,
        #[arg(short = 't', long, default_value = "")]
        token: String,
        #[arg(short = 'c', long, default_value = "/etc/bunbup/server.toml")]
        config: PathBuf,
    },
    #[command(alias = "ls")]
    List {
        #[arg(short = 'c', long, default_value = "/etc/bunbup/server.toml")]
        config: PathBuf,
    },
    #[command(alias = "rm")]
    Remove {
        name: String,
        #[arg(short = 'c', long, default_value = "/etc/bunbup/server.toml")]
        config: PathBuf,
    },
    /// Run all registered indexes on one port.
    Run {
        #[arg(short = 'c', long, default_value = "/etc/bunbup/server.toml")]
        config: PathBuf,
        #[arg(short = 'b', long)]
        bind: Option<String>,
        #[arg(short = 'P', long)]
        port: Option<u16>,
    },
    /// Start the installed systemd central service.
    #[command(alias = "up")]
    Start,
    /// Stop the installed systemd central service.
    #[command(alias = "down")]
    Stop,
    /// Show the installed systemd central service status.
    #[command(alias = "st")]
    Status,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum BodyEngineArg {
    Xberg,
    Anydoc,
}

#[derive(Debug, Subcommand)]
pub enum ConfigCommand {
    /// Show effective project configuration.
    Show {
        #[arg(long)]
        json: bool,
    },
    /// List supported settings and capability keys with their current values.
    List {
        /// Emit a machine-readable configuration catalog.
        #[arg(long)]
        json: bool,
    },
    /// Enable capabilities such as index.fulltext.name, index.vector.identity or search.body.
    Enable {
        #[arg(required = true)]
        capabilities: Vec<String>,
    },
    /// Disable capabilities such as index.body, search.fulltext.metadata or OCR.
    Disable {
        #[arg(required = true)]
        capabilities: Vec<String>,
    },
    /// Set a scalar setting using KEY VALUE or KEY=VALUE.
    #[command(
        after_help = "Run `bunbup config list` to see supported keys, values and aliases.\n\nExamples:\n  bunbup config set index.extraction_workers 8\n  bunbup config set extraction_workers=8"
    )]
    Set {
        #[arg(value_name = "KEY[=VALUE]")]
        key: String,
        #[arg(value_name = "VALUE")]
        value: Option<String>,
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
