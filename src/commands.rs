use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};

use crate::cli::SearchMode;
use crate::config::ProjectContext;
use crate::database::{Database, active_generation, now_ms};
use crate::embedding::{EmbeddingProvider, FastEmbedProvider};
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

pub async fn index(context: &ProjectContext, paths: Vec<PathBuf>) -> Result<()> {
    let config = context.load_config()?;
    let report = indexer::run(context, &config, &paths).await?;
    println!("generation: {}", report.generation);
    println!(
        "discovered={} indexed={} unchanged={} removed={} failed={} workers={} queue={}",
        report.discovered,
        report.indexed,
        report.unchanged,
        report.removed,
        report.failed,
        report.extraction_workers,
        report.queue_capacity
    );
    for failure in &report.failures {
        eprintln!("failed: {failure}");
    }
    if report.failed > 0 {
        bail!("indexing completed with {} failed file(s)", report.failed);
    }
    Ok(())
}

pub async fn watch(context: &ProjectContext, interval_override: Option<u64>) -> Result<()> {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    let configured = context.load_config()?;
    let interval_secs = interval_override.unwrap_or(configured.watch.interval_secs);
    if interval_secs == 0 {
        bail!("watch interval must be greater than zero");
    }

    println!("watching: {}", context.root.display());
    println!("interval: {interval_secs}s");
    println!("stop: Ctrl-C");
    let shutdown = Arc::new(AtomicBool::new(false));
    let signal = Arc::clone(&shutdown);
    ctrlc::set_handler(move || signal.store(true, Ordering::SeqCst))
        .context("cannot install Ctrl-C handler")?;

    loop {
        let config = context.load_config()?;
        let started_at = now_ms();
        match indexer::run(context, &config, &[]).await {
            Ok(report) => {
                println!(
                    "scan={} generation={} discovered={} indexed={} unchanged={} removed={} failed={} workers={} queue={}",
                    started_at,
                    report.generation,
                    report.discovered,
                    report.indexed,
                    report.unchanged,
                    report.removed,
                    report.failed,
                    report.extraction_workers,
                    report.queue_capacity
                );
                for failure in report.failures {
                    eprintln!("failed: {failure}");
                }
            }
            Err(error) => eprintln!("scan={started_at} failed: {error:#}"),
        }

        if shutdown.load(Ordering::SeqCst) {
            println!("watch stopped");
            return Ok(());
        }
        let deadline = Instant::now() + Duration::from_secs(interval_secs);
        while !shutdown.load(Ordering::SeqCst) && Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            std::thread::sleep(remaining.min(Duration::from_millis(250)));
        }
        if shutdown.load(Ordering::SeqCst) {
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
    let database =
        Database::open_active(&context.data_dir(&config), config.storage.lock_timeout_secs).await?;
    let report = database.status().await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("generation: {}", report.generation);
        println!("files: {}", report.files);
        println!("chunks: {}", report.chunks);
        println!("identity embeddings: {}", report.identity_embeddings);
        println!("content embeddings: {}", report.content_embeddings);
    }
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
