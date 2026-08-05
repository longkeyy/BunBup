use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use serde::Serialize;

use crate::cli::{ProgressMode, SearchMode};
use crate::config::ProjectContext;
use crate::database::{Database, active_generation, now_ms};
use crate::embedding::{EmbeddingProvider, FastEmbedProvider};
use crate::progress::{CancellationToken, IndexState, ProgressSession};
use crate::{indexer, search as search_engine};

const SCHEMA_TEMPLATE: &str = r#"version: 1
layers:
  raw:
    mutable: false
    description: Original files are read-only inputs.
  derived:
    mutable: true
    description: Extracted text, metadata, tags, chunks, full-text indexes and vectors.
  intent:
    mutable: true
    description: Project schema, purpose and retrieval policy.
entities:
  - file
  - chunk
  - tag
relations:
  - file_contains_chunk
  - file_has_tag
extensions:
  audio: disabled
  video: disabled
  http: reserved
  mcp: reserved
"#;

const PURPOSE_TEMPLATE: &str = r#"# BunBup Purpose

This project is a local, read-only search index over source files.

Retrieval priority is filename, directory, metadata, literal content, full text, then semantic similarity. Derived data may be rebuilt at any time; source files must never be modified. Audio and video extraction are intentionally disabled in version 1.
"#;

pub async fn init(
    context: &ProjectContext,
    sources: Vec<PathBuf>,
    no_fulltext: bool,
    no_vector: bool,
    force: bool,
) -> Result<()> {
    let mut config = if force || !context.config_path().exists() {
        context.default_config()
    } else {
        bail!(
            "configuration already exists: {}; pass --force to replace it",
            context.config_path().display()
        );
    };
    if !sources.is_empty() {
        config.sources.roots = sources;
    }
    config.index.fulltext = !no_fulltext;
    config.index.vector = !no_vector;
    config.search.fulltext_enabled = !no_fulltext;
    config.search.semantic_enabled = !no_vector;
    config.validate()?;
    config.write(&context.config_path(), force)?;

    let control_dir = context.root.join(".bunbup");
    fs::create_dir_all(&control_dir)?;
    write_control_file(&control_dir.join("schema.yaml"), SCHEMA_TEMPLATE, force)?;
    write_control_file(&control_dir.join("purpose.md"), PURPOSE_TEMPLATE, force)?;
    fs::create_dir_all(context.data_dir(&config))?;

    println!("initialized {}", context.root.display());
    println!("config: {}", context.config_path().display());
    for source in &config.sources.roots {
        println!("source: {}", source.display());
    }
    Ok(())
}

pub async fn index(
    context: &ProjectContext,
    paths: Vec<PathBuf>,
    progress_mode: ProgressMode,
    progress_interval: u64,
) -> Result<()> {
    let config = context.load_config()?;
    let cancellation = CancellationToken::default();
    install_shutdown_handler(&cancellation)?;
    let session = ProgressSession::start(
        &context.data_dir(&config),
        progress_mode,
        progress_interval,
        config.index.extraction_workers,
        config.index.queue_capacity,
    )?;
    let control = indexer::RunControl::new(cancellation, session.tracker());
    let result = indexer::run_with_control(context, &config, &paths, control).await;
    let report = match result {
        Ok(report) => report,
        Err(error) => {
            let _ = session.finish("failed", Some(format!("{error:#}")));
            return Err(error);
        }
    };
    let final_state = if report.cancelled {
        "cancelled"
    } else if report.failed > 0 {
        "failed"
    } else {
        "completed"
    };
    session.finish(final_state, None)?;
    println!("generation: {}", report.generation);
    println!(
        "discovered={} indexed={} unchanged={} removed={} failed={} cancelled={} workers={} queue={}",
        report.discovered,
        report.indexed,
        report.unchanged,
        report.removed,
        report.failed,
        report.cancelled,
        report.extraction_workers,
        report.queue_capacity
    );
    for failure in &report.failures {
        eprintln!("failed: {failure}");
    }
    if report.failed > 0 {
        bail!("indexing completed with {} failed file(s)", report.failed);
    }
    if report.cancelled {
        println!("indexing stopped after active files completed");
    }
    Ok(())
}

pub async fn watch(
    context: &ProjectContext,
    interval_override: Option<u64>,
    progress_mode: ProgressMode,
    progress_interval: u64,
) -> Result<()> {
    let cancellation = CancellationToken::default();
    install_shutdown_handler(&cancellation)?;
    watch_with_shutdown(
        context,
        interval_override,
        cancellation,
        progress_mode,
        progress_interval,
        true,
    )
    .await
}

pub async fn watch_with_shutdown(
    context: &ProjectContext,
    interval_override: Option<u64>,
    cancellation: CancellationToken,
    progress_mode: ProgressMode,
    progress_interval: u64,
    announce: bool,
) -> Result<()> {
    use std::time::{Duration, Instant};

    let configured = context.load_config()?;
    let interval_secs = interval_override.unwrap_or(configured.watch.interval_secs);
    if interval_secs == 0 {
        bail!("watch interval must be greater than zero");
    }

    if announce {
        println!("watching: {}", context.root.display());
        println!("interval: {interval_secs}s");
        println!("stop: Ctrl-C");
    }

    loop {
        let config = context.load_config()?;
        let started_at = now_ms();
        let session = ProgressSession::start(
            &context.data_dir(&config),
            progress_mode,
            progress_interval,
            config.index.extraction_workers,
            config.index.queue_capacity,
        )?;
        let control = indexer::RunControl::new(cancellation.clone(), session.tracker());
        match indexer::run_with_control(context, &config, &[], control).await {
            Ok(report) => {
                let final_state = if report.cancelled {
                    "cancelled"
                } else if report.failed > 0 {
                    "failed"
                } else {
                    "completed"
                };
                session.finish(final_state, None)?;
                println!(
                    "scan={} generation={} discovered={} indexed={} unchanged={} removed={} failed={} cancelled={} workers={} queue={}",
                    started_at,
                    report.generation,
                    report.discovered,
                    report.indexed,
                    report.unchanged,
                    report.removed,
                    report.failed,
                    report.cancelled,
                    report.extraction_workers,
                    report.queue_capacity
                );
                for failure in report.failures {
                    eprintln!("failed: {failure}");
                }
            }
            Err(error) => {
                let _ = session.finish("failed", Some(format!("{error:#}")));
                eprintln!("scan={started_at} failed: {error:#}");
            }
        }

        if cancellation.is_cancelled() {
            println!("watch stopped");
            return Ok(());
        }
        let deadline = Instant::now() + Duration::from_secs(interval_secs);
        while !cancellation.is_cancelled() && Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            std::thread::sleep(remaining.min(Duration::from_millis(250)));
        }
        if cancellation.is_cancelled() {
            println!("watch stopped");
            return Ok(());
        }
    }
}

pub async fn search(
    context: &ProjectContext,
    query: String,
    mode: SearchMode,
    limit: usize,
    explain: bool,
    json: bool,
) -> Result<()> {
    let config = context.load_config()?;
    let results = search_engine::search(context, &config, &query, mode, limit, explain).await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&results)?);
        return Ok(());
    }
    for result in results {
        println!(
            "{:.5}\t{}\t[{}]",
            result.score,
            result.path,
            result.channels.join(",")
        );
        if !result.tags.is_empty() {
            println!("  tags: {}", result.tags.join(", "));
        }
        if let Some(snippet) = result.snippet {
            let line = result
                .line_start
                .map(|value| format!("line {value}: "))
                .unwrap_or_default();
            println!("  {line}{}", single_line(&snippet));
        }
        if let Some(explanation) = result.explanation {
            for item in explanation {
                println!("  why: {item}");
            }
        }
    }
    Ok(())
}

pub async fn grep(
    context: &ProjectContext,
    pattern: String,
    fixed: bool,
    ignore_case: bool,
    context_lines: usize,
    limit: usize,
    json: bool,
) -> Result<()> {
    let config = context.load_config()?;
    let database =
        Database::open_active(&context.data_dir(&config), config.storage.lock_timeout_secs).await?;
    let files = database.list_files().await?;
    let results =
        search_engine::grep_files(&files, &pattern, fixed, ignore_case, context_lines, limit)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&results)?);
    } else {
        for result in results {
            println!("{}:{}", result.path, result.line);
            println!("  {}", single_line(&result.snippet));
        }
    }
    Ok(())
}

pub async fn status(context: &ProjectContext, json: bool) -> Result<()> {
    let config = context.load_config()?;
    let data_dir = context.data_dir(&config);
    let index = crate::progress::read_state(&data_dir)?;
    if index
        .as_ref()
        .is_some_and(|state| state.is_running() && crate::daemon::process_is_running(state.pid))
    {
        let report = ProjectStatus::indexing(index);
        print_project_status(&report, json)?;
        return Ok(());
    }
    let database = Database::open_active(&data_dir, config.storage.lock_timeout_secs).await?;
    let database_report = database.status().await?;
    let report = ProjectStatus::ready(index, database_report);
    print_project_status(&report, json)
}

#[derive(Serialize)]
struct ProjectStatus {
    index: Option<IndexState>,
    generation: Option<String>,
    files: Option<usize>,
    chunks: Option<usize>,
    identity_embeddings: Option<usize>,
    content_embeddings: Option<usize>,
}

impl ProjectStatus {
    fn indexing(index: Option<IndexState>) -> Self {
        Self {
            index,
            generation: None,
            files: None,
            chunks: None,
            identity_embeddings: None,
            content_embeddings: None,
        }
    }

    fn ready(index: Option<IndexState>, report: crate::model::StatusReport) -> Self {
        Self {
            index,
            generation: Some(report.generation),
            files: Some(report.files),
            chunks: Some(report.chunks),
            identity_embeddings: Some(report.identity_embeddings),
            content_embeddings: Some(report.content_embeddings),
        }
    }
}

fn print_project_status(report: &ProjectStatus, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    if let Some(index) = &report.index {
        println!("index state: {}", index.state);
        println!(
            "index progress: {}/{} indexed={} unchanged={} failed={} stage={}",
            index.completed, index.total, index.indexed, index.unchanged, index.failed, index.stage
        );
        if index.is_running() && report.generation.is_none() {
            println!("database counts: unavailable while indexing");
            return Ok(());
        }
    }
    println!(
        "generation: {}",
        report.generation.as_deref().unwrap_or("-")
    );
    println!("files: {}", report.files.unwrap_or_default());
    println!("chunks: {}", report.chunks.unwrap_or_default());
    println!(
        "identity embeddings: {}",
        report.identity_embeddings.unwrap_or_default()
    );
    println!(
        "content embeddings: {}",
        report.content_embeddings.unwrap_or_default()
    );
    Ok(())
}

fn install_shutdown_handler(cancellation: &CancellationToken) -> Result<()> {
    let flag = cancellation.flag();
    ctrlc::set_handler(move || flag.store(true, std::sync::atomic::Ordering::SeqCst))
        .context("cannot install shutdown signal handler")?;
    Ok(())
}

pub async fn lint(context: &ProjectContext) -> Result<()> {
    let config = context.load_config()?;
    config.validate()?;
    let data_dir = context.data_dir(&config);
    let generation = active_generation(&data_dir)?;
    let database = Database::open_active(&data_dir, config.storage.lock_timeout_secs).await?;
    let files = database.list_files().await?;
    let mut problems = Vec::new();
    for file in &files {
        if !PathBuf::from(&file.path).exists() {
            problems.push(format!("source is missing: {}", file.path));
        }
        if !PathBuf::from(&file.cache_path).exists() {
            problems.push(format!("extracted cache is missing: {}", file.cache_path));
        }
    }
    if !problems.is_empty() {
        for problem in &problems {
            eprintln!("lint: {problem}");
        }
        bail!("lint found {} problem(s)", problems.len());
    }
    println!("ok: config version {}", config.version);
    println!("ok: active generation {generation}");
    println!("ok: {} indexed file(s)", files.len());
    Ok(())
}

pub async fn model_pull(context: &ProjectContext, llm: bool) -> Result<()> {
    let config = context.load_config()?;
    if llm {
        crate::llm::pull_model(&config.enrichment).await?;
        println!("model: {}", config.enrichment.llm_model);
        println!("provider: {}", config.enrichment.llm_provider);
        println!("endpoint: {}", config.enrichment.llm_endpoint);
        return Ok(());
    }
    let model_dir = context.data_dir(&config).join("models/fastembed");
    let mut provider = FastEmbedProvider::load(&config.embedding, &model_dir, true)?;
    let vector = provider.embed(vec!["BunBup model verification".to_string()])?;
    println!("model: {}", provider.model_name());
    println!("dimension: {}", vector.first().map(Vec::len).unwrap_or(0));
    println!("cache: {}", model_dir.display());
    Ok(())
}

fn write_control_file(path: &std::path::Path, content: &str, force: bool) -> Result<()> {
    if path.exists() && !force {
        return Ok(());
    }
    fs::write(path, content).with_context(|| format!("cannot write {}", path.display()))?;
    Ok(())
}

fn single_line(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}
