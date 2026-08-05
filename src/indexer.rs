use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use anyhow::{Context, Result, bail};
use ignore::WalkBuilder;
use serde::Serialize;
use tokio::sync::Semaphore;
use tokio::task::{JoinError, JoinSet};

use crate::config::{Config, ProjectContext};
use crate::database::{Database, now_ms};
use crate::embedding::{EmbeddingProvider, FastEmbedProvider};
use crate::extractor::{ExtractedFile, extract_file};
use crate::llm::{TagInput, extract_tags, merge_tags, should_enrich};
use crate::model::{ChunkRecord, EmbeddingRecord, FileRecord, FileSummary};
use crate::progress::{CancellationToken, ProgressTracker};
use crate::tags::{TagCandidate, candidates, rank_lexical, rank_with_embeddings};
use crate::text::{TextChunk, chunks, sha256_text, tokenize_for_fts};

#[derive(Debug, Default, Serialize)]
pub struct IndexReport {
    pub generation: String,
    pub extraction_workers: usize,
    pub queue_capacity: usize,
    pub discovered: usize,
    pub indexed: usize,
    pub unchanged: usize,
    pub removed: usize,
    pub failed: usize,
    pub cancelled: bool,
    pub failures: Vec<String>,
}

#[derive(Clone, Default)]
pub struct RunControl {
    pub cancellation: CancellationToken,
    pub progress: Option<ProgressTracker>,
}

impl RunControl {
    pub fn new(cancellation: CancellationToken, progress: ProgressTracker) -> Self {
        Self {
            cancellation,
            progress: Some(progress),
        }
    }
}

pub async fn run(
    context: &ProjectContext,
    config: &Config,
    source_overrides: &[PathBuf],
) -> Result<IndexReport> {
    run_with_control(context, config, source_overrides, RunControl::default()).await
}

pub async fn run_with_control(
    context: &ProjectContext,
    config: &Config,
    source_overrides: &[PathBuf],
    control: RunControl,
) -> Result<IndexReport> {
    let roots = context.source_roots(config, source_overrides);
    if roots.is_empty() {
        bail!("no source roots exist; configure one or pass a path to `bunbup index`");
    }
    let data_dir = context.data_dir(config);
    fs::create_dir_all(data_dir.join("cache/extracted"))?;
    fs::create_dir_all(data_dir.join("models/fastembed"))?;

    if let Some(progress) = &control.progress {
        progress.set_stage("discover");
    }
    let discovery = discover(&roots, config, &data_dir, &control)?;
    if let Some(progress) = &control.progress {
        progress.set_total(discovery.paths.len());
    }
    let mut report = IndexReport {
        extraction_workers: config.index.extraction_workers,
        queue_capacity: config.index.queue_capacity,
        discovered: discovery.paths.len(),
        cancelled: control.cancellation.is_cancelled(),
        ..Default::default()
    };
    if report.cancelled {
        return Ok(report);
    }

    let database =
        Database::open_or_create_active(&data_dir, config.storage.lock_timeout_secs).await?;
    report.generation.clone_from(&database.generation);
    if let Some(progress) = &control.progress {
        progress.set_generation(&database.generation);
        progress.set_stage("inspect");
    }
    let existing = database
        .list_files()
        .await?
        .into_iter()
        .map(|file| (file.path.clone(), file))
        .collect::<HashMap<_, _>>();
    let pipeline_signature = pipeline_signature(config)?;
    let mut seen = HashSet::new();
    let mut embedder = None;
    let pipeline = FilePipeline {
        database: &database,
        config,
        data_dir: &data_dir,
        embedding_enabled: config.index.vector,
    };
    let worker_config = Arc::new(config.clone());
    let worker_data_dir = Arc::new(data_dir.clone());
    let semaphore = Arc::new(Semaphore::new(config.index.extraction_workers));
    let max_in_flight = config
        .index
        .extraction_workers
        .saturating_add(config.index.queue_capacity)
        .max(1);
    let mut tasks = JoinSet::new();

    for (root, path) in discovery.paths {
        if control.cancellation.is_cancelled() {
            report.cancelled = true;
            break;
        }
        let absolute = path.canonicalize().unwrap_or(path.clone());
        let path_string = absolute.to_string_lossy().into_owned();
        seen.insert(path_string.clone());
        let inspection = inspect_file(
            root,
            absolute.clone(),
            existing.get(&path_string),
            &pipeline_signature,
        );
        let job = match inspection {
            Ok(FileInspection::Unchanged {
                file_id,
                size,
                modified_ns,
                seen_at_ms,
            }) => {
                match database
                    .mark_file_seen(&file_id, size, modified_ns, &pipeline_signature, seen_at_ms)
                    .await
                {
                    Ok(()) => {
                        report.unchanged += 1;
                        if let Some(progress) = &control.progress {
                            progress.unchanged();
                        }
                    }
                    Err(error) => {
                        record_failure(&mut report, &absolute, error);
                        if let Some(progress) = &control.progress {
                            progress.failed(false);
                        }
                    }
                }
                continue;
            }
            Ok(FileInspection::Changed(job)) => job,
            Err(error) => {
                record_failure(&mut report, &absolute, error);
                if let Some(progress) = &control.progress {
                    progress.failed(false);
                }
                continue;
            }
        };

        while tasks.len() >= max_in_flight {
            let Some(joined) = tasks.join_next().await else {
                break;
            };
            finish_prepared(
                joined,
                &pipeline,
                &mut embedder,
                &mut report,
                control.progress.as_ref(),
            )
            .await;
        }

        let task_config = Arc::clone(&worker_config);
        let task_data_dir = Arc::clone(&worker_data_dir);
        let task_semaphore = Arc::clone(&semaphore);
        let task_cancellation = control.cancellation.clone();
        let task_progress = control.progress.clone();
        let display_path = job.path.clone();
        tasks.spawn(async move {
            let result = match task_semaphore.acquire_owned().await {
                Ok(_permit) if task_cancellation.is_cancelled() => Ok(None),
                Ok(_permit) => {
                    if let Some(progress) = &task_progress {
                        progress.extraction_started(&display_path);
                    }
                    prepare_file(job, &task_config, &task_data_dir)
                        .await
                        .map(Some)
                }
                Err(error) => Err(anyhow::Error::new(error).context("index worker pool closed")),
            };
            PreparedTaskResult {
                path: display_path,
                result,
            }
        });
    }

    while let Some(joined) = tasks.join_next().await {
        finish_prepared(
            joined,
            &pipeline,
            &mut embedder,
            &mut report,
            control.progress.as_ref(),
        )
        .await;
    }

    report.cancelled |= control.cancellation.is_cancelled();

    for error in discovery.errors {
        report.failed += 1;
        report.failures.push(format!("discovery: {error}"));
        if let Some(progress) = &control.progress {
            progress.discovery_failed();
        }
    }

    if source_overrides.is_empty() && report.failed == 0 && !report.cancelled {
        if let Some(progress) = &control.progress {
            progress.set_stage("finalize");
        }
        for file in existing.values().filter(|file| !seen.contains(&file.path)) {
            database.remove_file(&file.file_id).await?;
            report.removed += 1;
            if let Some(progress) = &control.progress {
                progress.removed();
            }
        }
    }

    Ok(report)
}

enum FileInspection {
    Changed(FileJob),
    Unchanged {
        file_id: String,
        size: u64,
        modified_ns: u64,
        seen_at_ms: u64,
    },
}

struct FileJob {
    root: PathBuf,
    path: PathBuf,
    size: u64,
    modified_ns: u64,
    seen_at_ms: u64,
    pipeline_signature: String,
}

struct PreparedFile {
    path: PathBuf,
    content: String,
    candidates: Vec<TagCandidate>,
    text_chunks: Vec<TextChunk>,
    chunk_records: Vec<ChunkRecord>,
    record: FileRecord,
}

struct PreparedTaskResult {
    path: PathBuf,
    result: Result<Option<PreparedFile>>,
}

struct FilePipeline<'a> {
    database: &'a Database,
    config: &'a Config,
    data_dir: &'a Path,
    embedding_enabled: bool,
}

fn inspect_file(
    root: PathBuf,
    path: PathBuf,
    existing: Option<&FileSummary>,
    pipeline_signature: &str,
) -> Result<FileInspection> {
    let metadata = fs::metadata(&path)?;
    let size = metadata.len();
    let modified_ns = metadata_modified_ns(&metadata);
    let seen_at_ms = now_ms();
    if existing.is_some_and(|file| {
        file.size == size
            && file.modified_ns == modified_ns
            && file.pipeline_signature == pipeline_signature
    }) {
        let file = existing.expect("existing file was checked");
        return Ok(FileInspection::Unchanged {
            file_id: file.file_id.clone(),
            size,
            modified_ns,
            seen_at_ms,
        });
    }
    Ok(FileInspection::Changed(FileJob {
        root,
        path,
        size,
        modified_ns,
        seen_at_ms,
        pipeline_signature: pipeline_signature.to_string(),
    }))
}

async fn prepare_file(job: FileJob, config: &Config, data_dir: &Path) -> Result<PreparedFile> {
    let FileJob {
        root,
        path,
        size,
        modified_ns,
        seen_at_ms,
        pipeline_signature,
    } = job;

    let relative = path.strip_prefix(&root).unwrap_or(&path);
    let relative_string = relative.to_string_lossy().into_owned();
    let root_string = root.to_string_lossy().into_owned();
    let file_id = sha256_text(&format!("{root_string}\0{relative_string}"));
    let file_name = path
        .file_name()
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_default();
    let stem = path
        .file_stem()
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_default();
    let extension = path
        .extension()
        .map(|value| value.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let dir_path = relative
        .parent()
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_default();

    let extracted = extract_file(&path, &config.extraction).await?;
    let ExtractedFile {
        content,
        mime_type,
        metadata,
        metadata_text,
        status: extraction_status,
    } = extracted;
    let content_hash = sha256_text(&content);
    let cache_path = data_dir
        .join("cache/extracted")
        .join(format!("{content_hash}.txt"));
    let text_chunks = chunks(&content, &config.chunking);
    let candidates = candidates(
        &stem,
        relative,
        &metadata_text,
        &content,
        config.enrichment.candidate_limit,
    );
    let identity_text = format!(
        "name: {file_name}\npath: {relative_string}\nmetadata: {}",
        metadata_text
    );

    let chunk_records: Vec<_> = text_chunks
        .iter()
        .enumerate()
        .map(|(ordinal, chunk)| {
            let chunk_id = sha256_text(&format!("{file_id}:{ordinal}:{}", chunk.hash));
            ChunkRecord {
                chunk_id,
                file_id: file_id.clone(),
                ordinal,
                text: chunk.text.clone(),
                fts_text: if config.index.fulltext {
                    tokenize_for_fts(&chunk.text)
                } else {
                    String::new()
                },
                line_start: chunk.line_start,
                line_end: chunk.line_end,
                content_hash: chunk.hash.clone(),
            }
        })
        .collect();

    let record = FileRecord {
        file_id,
        root: root_string,
        path: path.to_string_lossy().into_owned(),
        relative_path: relative_string,
        name: file_name.clone(),
        name_fts: tokenize_for_fts(&file_name),
        stem,
        extension,
        dir_path: dir_path.clone(),
        dir_fts: tokenize_for_fts(&dir_path),
        mime_type,
        size,
        modified_ns,
        content_hash,
        pipeline_signature,
        cache_path: cache_path.to_string_lossy().into_owned(),
        metadata,
        metadata_text: metadata_text.clone(),
        metadata_fts: tokenize_for_fts(&metadata_text),
        identity_text,
        tags: Vec::new(),
        chunk_count: chunk_records.len(),
        indexed_at_ms: 0,
        last_seen_at_ms: seen_at_ms,
        extraction_status,
        embedding_status: String::new(),
        enrichment_status: config.enrichment.mode.clone(),
    };

    let final_metadata = fs::metadata(&path)?;
    if final_metadata.len() != size || metadata_modified_ns(&final_metadata) != modified_ns {
        bail!("file changed while it was being indexed; it will be retried on the next scan");
    }

    Ok(PreparedFile {
        path,
        content,
        candidates,
        text_chunks,
        chunk_records,
        record,
    })
}

async fn finish_prepared(
    joined: std::result::Result<PreparedTaskResult, JoinError>,
    pipeline: &FilePipeline<'_>,
    embedder: &mut Option<FastEmbedProvider>,
    report: &mut IndexReport,
    progress: Option<&ProgressTracker>,
) {
    let prepared = match joined {
        Ok(PreparedTaskResult {
            path,
            result: Ok(Some(prepared)),
        }) => (path, prepared),
        Ok(PreparedTaskResult {
            result: Ok(None), ..
        }) => return,
        Ok(PreparedTaskResult {
            path,
            result: Err(error),
        }) => {
            record_failure(report, &path, error);
            if let Some(progress) = progress {
                progress.failed(true);
            }
            return;
        }
        Err(error) => {
            report.failed += 1;
            report
                .failures
                .push(format!("index worker terminated: {error}"));
            if let Some(progress) = progress {
                progress.failed(true);
            }
            return;
        }
    };
    let (path, prepared) = prepared;
    match index_prepared_file(pipeline, prepared, embedder, progress).await {
        Ok(()) => {
            report.indexed += 1;
            if let Some(progress) = progress {
                progress.indexed();
            }
        }
        Err(error) => {
            record_failure(report, &path, error);
            if let Some(progress) = progress {
                progress.failed(true);
            }
        }
    }
}

async fn index_prepared_file(
    pipeline: &FilePipeline<'_>,
    mut prepared: PreparedFile,
    embedder: &mut Option<FastEmbedProvider>,
    progress: Option<&ProgressTracker>,
) -> Result<()> {
    let config = pipeline.config;
    fs::write(&prepared.record.cache_path, &prepared.content)?;
    let mut identity_embedding = None;
    let mut chunk_embeddings = Vec::new();
    let mut tags;
    let embedding_status;
    if pipeline.embedding_enabled
        && let Some(progress) = progress
    {
        progress.embedding(&prepared.path, prepared.text_chunks.len());
    }
    if pipeline.embedding_enabled && embedder.is_none() {
        *embedder = Some(FastEmbedProvider::load(
            &config.embedding,
            &pipeline.data_dir.join("models/fastembed"),
            true,
        )?);
    }
    if let Some(provider) = embedder.as_mut() {
        let semantic_tagging = config.enrichment.mode == "embedding";
        let candidate_count = if semantic_tagging {
            prepared.candidates.len()
        } else {
            0
        };
        let mut inputs = Vec::with_capacity(1 + prepared.text_chunks.len() + candidate_count);
        inputs.push(prepared.record.identity_text.clone());
        inputs.extend(prepared.text_chunks.iter().map(|chunk| chunk.text.clone()));
        if semantic_tagging {
            inputs.extend(
                prepared
                    .candidates
                    .iter()
                    .map(|candidate| candidate.value.clone()),
            );
        }
        let vectors = provider.embed(inputs)?;
        let chunk_end = 1 + prepared.text_chunks.len();
        let document_vectors = &vectors[..chunk_end];
        let candidate_vectors = &vectors[chunk_end..];
        tags = if semantic_tagging {
            rank_with_embeddings(
                &prepared.candidates,
                candidate_vectors,
                document_vectors,
                provider.dimension(),
                config.enrichment.max_tags,
                config.enrichment.mmr_lambda,
            )
        } else {
            rank_lexical(&prepared.candidates, config.enrichment.max_tags)
        };
        identity_embedding = Some(EmbeddingRecord {
            embedding_id: prepared.record.file_id.clone(),
            file_id: prepared.record.file_id.clone(),
            chunk_id: None,
            text: prepared.record.identity_text.clone(),
            line_start: None,
            line_end: None,
            model: provider.model_name().to_string(),
            vector: vectors[0].clone(),
        });
        for (ordinal, (chunk, vector)) in prepared
            .text_chunks
            .iter()
            .zip(&vectors[1..chunk_end])
            .enumerate()
        {
            let chunk_id = sha256_text(&format!(
                "{}:{ordinal}:{}",
                prepared.record.file_id, chunk.hash
            ));
            chunk_embeddings.push(EmbeddingRecord {
                embedding_id: chunk_id.clone(),
                file_id: prepared.record.file_id.clone(),
                chunk_id: Some(chunk_id),
                text: chunk.text.clone(),
                line_start: Some(chunk.line_start),
                line_end: Some(chunk.line_end),
                model: provider.model_name().to_string(),
                vector: vector.clone(),
            });
        }
        embedding_status = "ok".to_string();
    } else {
        tags = rank_lexical(&prepared.candidates, config.enrichment.max_tags);
        embedding_status = "disabled".to_string();
    }

    let mut enrichment_status = config.enrichment.mode.clone();
    if should_enrich(&config.enrichment, tags.len()) {
        let request = TagInput {
            name: &prepared.record.name,
            relative_path: &prepared.record.relative_path,
            metadata: &prepared.record.metadata_text,
            content: &prepared.content,
            existing_tags: &tags,
        };
        match extract_tags(&config.enrichment, request).await {
            Ok(generated) => {
                tags = merge_tags(tags, generated, config.enrichment.max_tags);
                enrichment_status = format!(
                    "{}+ollama:{}",
                    enrichment_status, config.enrichment.llm_model
                );
            }
            Err(error) if config.enrichment.llm_policy == "fallback" => {
                eprintln!(
                    "warning: optional LLM enrichment failed for {}: {error:#}",
                    prepared.path.display()
                );
                enrichment_status.push_str("+ollama-unavailable");
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("LLM enrichment failed for {}", prepared.path.display())
                });
            }
        }
    }

    prepared.record.tags = tags;
    prepared.record.indexed_at_ms = now_ms();
    prepared.record.embedding_status = embedding_status;
    prepared.record.enrichment_status = enrichment_status;
    if let Some(progress) = progress {
        progress.database(&prepared.path);
    }
    pipeline.database.upsert_file(&prepared.record).await?;
    pipeline
        .database
        .replace_file_children(
            &prepared.record.file_id,
            &prepared.chunk_records,
            identity_embedding.as_ref(),
            &chunk_embeddings,
        )
        .await?;
    Ok(())
}

fn record_failure(report: &mut IndexReport, path: &Path, error: anyhow::Error) {
    report.failed += 1;
    report
        .failures
        .push(format!("{}: {error:#}", path.display()));
}

fn pipeline_signature(config: &Config) -> Result<String> {
    #[derive(Serialize)]
    struct IndexSignature {
        fulltext: bool,
        vector: bool,
    }
    let index = IndexSignature {
        fulltext: config.index.fulltext,
        vector: config.index.vector,
    };
    let serialized = serde_json::to_string(&(
        index,
        &config.extraction,
        &config.chunking,
        &config.embedding,
        &config.enrichment,
    ))?;
    Ok(sha256_text(&serialized))
}

fn metadata_modified_ns(metadata: &fs::Metadata) -> u64 {
    metadata
        .modified()
        .unwrap_or(UNIX_EPOCH)
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64
}

struct Discovery {
    paths: Vec<(PathBuf, PathBuf)>,
    errors: Vec<String>,
}

fn discover(
    roots: &[PathBuf],
    config: &Config,
    data_dir: &Path,
    control: &RunControl,
) -> Result<Discovery> {
    let mut output = Vec::new();
    let mut errors = Vec::new();
    let mut seen = HashSet::new();
    let max_size = config.sources.max_file_size_mb * 1024 * 1024;
    for root in roots {
        if control.cancellation.is_cancelled() {
            break;
        }
        let root = root.canonicalize().unwrap_or_else(|_| root.clone());
        let mut builder = WalkBuilder::new(&root);
        builder
            .hidden(!config.sources.include_hidden)
            .follow_links(config.sources.follow_symlinks)
            .git_ignore(true)
            .git_exclude(true);
        for entry in builder.build() {
            if control.cancellation.is_cancelled() {
                break;
            }
            let entry = match entry {
                Ok(value) => value,
                Err(error) => {
                    errors.push(error.to_string());
                    continue;
                }
            };
            let path = entry.path();
            if !entry.file_type().is_some_and(|kind| kind.is_file())
                || is_excluded(path, data_dir, &config.sources.exclude)
                || is_disabled_media(path, config)
            {
                continue;
            }
            let metadata = match entry.metadata() {
                Ok(value) => value,
                Err(error) => {
                    errors.push(format!("{}: {error}", path.display()));
                    continue;
                }
            };
            if metadata.len() > max_size {
                continue;
            }
            let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
            if seen.insert(canonical.clone()) {
                output.push((root.clone(), canonical));
                if let Some(progress) = &control.progress {
                    progress.discovered();
                }
            }
        }
    }
    output.sort_by(|left, right| left.1.cmp(&right.1));
    Ok(Discovery {
        paths: output,
        errors,
    })
}

fn is_excluded(path: &Path, data_dir: &Path, excludes: &[String]) -> bool {
    if path.starts_with(data_dir) {
        return true;
    }
    path.components().any(|component| {
        let value = component.as_os_str().to_string_lossy();
        excludes.iter().any(|excluded| excluded == &value)
    })
}

fn is_disabled_media(path: &Path, config: &Config) -> bool {
    let extension = path
        .extension()
        .map(|value| value.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let audio = matches!(extension.as_str(), "mp3" | "wav" | "flac" | "m4a" | "ogg");
    let video = matches!(extension.as_str(), "mp4" | "mkv" | "mov" | "webm" | "avi");
    (audio && !config.extraction.audio) || (video && !config.extraction.video)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrency_settings_do_not_change_pipeline_signature() -> Result<()> {
        let mut config = Config::default();
        let original = pipeline_signature(&config)?;
        config.index.extraction_workers += 3;
        config.index.queue_capacity += 7;
        assert_eq!(pipeline_signature(&config)?, original);
        Ok(())
    }
}
