use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use ignore::WalkBuilder;
use serde::Serialize;
use tokio::sync::Semaphore;
use tokio::task::{JoinError, JoinSet};

use crate::config::{Config, IndexWriterConfig, ProjectContext};
use crate::database::{Database, now_ms};
use crate::embedding::{EmbeddingProvider, FastEmbedProvider};
use crate::extractor::{ExtractedFile, extract_file, lightweight_metadata};
use crate::llm::{TagInput, extract_tags, merge_tags, should_enrich};
use crate::model::{
    CapabilityState, ChunkRecord, EmbeddingRecord, FileRecord, FileScanState, FileSummary,
};
use crate::progress::{CancellationToken, ProgressTracker};
use crate::tags::{TagCandidate, candidates, rank_lexical, rank_with_embeddings};
use crate::text::{TextChunk, chunks, sha256_text, tokenize_for_fts};

#[derive(Debug, Default, Serialize)]
pub struct IndexReport {
    pub generation: String,
    pub storage_engine: String,
    pub extraction_workers: usize,
    pub queue_capacity: usize,
    pub write_batch_size: usize,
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
    pub database: Option<Database>,
}

impl RunControl {
    pub fn new(cancellation: CancellationToken, progress: ProgressTracker) -> Self {
        Self {
            cancellation,
            progress: Some(progress),
            database: None,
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
        write_batch_size: config.storage.write_batch_size,
        discovered: discovery.paths.len(),
        cancelled: control.cancellation.is_cancelled(),
        ..Default::default()
    };
    if report.cancelled {
        return Ok(report);
    }

    let database = match control.database.clone() {
        Some(database) => database,
        None => {
            Database::open_or_create_active_with_cache(
                &data_dir,
                config.storage.lock_timeout_secs,
                config.storage.engine,
                config.storage.block_cache_mb,
            )
            .await?
        }
    };
    report.generation.clone_from(&database.generation);
    report.storage_engine = database.engine.as_str().to_string();
    if let Some(progress) = &control.progress {
        progress.set_generation(&database.generation);
        progress.set_stage("inspect");
    }
    let mut existing = database
        .list_file_scan_states()
        .await?
        .into_iter()
        .map(|file| (file.path.clone(), file))
        .collect::<HashMap<_, _>>();
    let mut embedder = None;
    let pipeline = FilePipeline {
        config,
        data_dir: &data_dir,
        embedding_enabled: config.index.vector.identity || config.index.vector.body,
    };
    let mut writer = FileBatchWriter::new(&database, &config.index.writer);
    let worker_config = Arc::new(config.clone());
    let worker_data_dir = Arc::new(data_dir.clone());
    let semaphore = Arc::new(Semaphore::new(config.index.extraction_workers));
    let max_in_flight = config
        .index
        .extraction_workers
        .saturating_add(config.index.queue_capacity)
        .max(1);
    let mut tasks = JoinSet::new();
    let mut priority_jobs = Vec::new();
    let mut backfill_jobs = Vec::new();
    let mut unchanged_batch = Vec::with_capacity(config.storage.write_batch_size);
    let scan_seen_at_ms = now_ms();

    for discovered in discovery.paths {
        if control.cancellation.is_cancelled() {
            report.cancelled = true;
            break;
        }
        let DiscoveredFile {
            root,
            path: absolute,
            size,
            modified_ns,
        } = discovered;
        let path_string = absolute.to_string_lossy().into_owned();
        let previous = existing.remove(&path_string);
        let targets = target_capabilities(config, &absolute)?;
        let pipeline_signature = capability_signature(&targets)?;
        let inspection = inspect_file(
            root,
            absolute.clone(),
            size,
            modified_ns,
            previous.as_ref(),
            &pipeline_signature,
            targets,
        );
        match inspection {
            Ok(FileInspection::Unchanged { file_id }) => {
                unchanged_batch.push(SeenFile {
                    file_id,
                    path: absolute,
                });
                if unchanged_batch.len() >= config.storage.write_batch_size {
                    flush_seen_batch(
                        &database,
                        &mut unchanged_batch,
                        scan_seen_at_ms,
                        &mut report,
                        control.progress.as_ref(),
                    )
                    .await;
                }
                continue;
            }
            Ok(FileInspection::Changed(job)) => {
                if job.source_changed {
                    priority_jobs.push(job);
                } else {
                    backfill_jobs.push(job);
                }
                continue;
            }
            Err(error) => {
                record_failure(&mut report, &absolute, error);
                if let Some(progress) = &control.progress {
                    progress.failed(false);
                }
                continue;
            }
        }
    }

    flush_seen_batch(
        &database,
        &mut unchanged_batch,
        scan_seen_at_ms,
        &mut report,
        control.progress.as_ref(),
    )
    .await;

    hydrate_existing_files(
        &database,
        &mut priority_jobs,
        &mut backfill_jobs,
        config.storage.write_batch_size,
    )
    .await?;

    for job in priority_jobs.into_iter().chain(backfill_jobs) {
        if control.cancellation.is_cancelled() {
            report.cancelled = true;
            break;
        }
        while tasks.len() >= max_in_flight {
            let joined = if writer.has_pending() {
                tokio::select! {
                    joined = tasks.join_next() => joined,
                    _ = tokio::time::sleep(writer.time_until_flush()) => {
                        writer.flush(&mut report, control.progress.as_ref()).await;
                        continue;
                    }
                }
            } else {
                tasks.join_next().await
            };
            let Some(joined) = joined else {
                break;
            };
            finish_prepared(
                joined,
                &pipeline,
                &mut embedder,
                &mut writer,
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
                    prepare_file(*job, &task_config, &task_data_dir)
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

    while !tasks.is_empty() {
        let joined = if writer.has_pending() {
            tokio::select! {
                joined = tasks.join_next() => joined,
                _ = tokio::time::sleep(writer.time_until_flush()) => {
                    writer.flush(&mut report, control.progress.as_ref()).await;
                    continue;
                }
            }
        } else {
            tasks.join_next().await
        };
        let Some(joined) = joined else {
            break;
        };
        finish_prepared(
            joined,
            &pipeline,
            &mut embedder,
            &mut writer,
            &mut report,
            control.progress.as_ref(),
        )
        .await;
    }
    writer.flush(&mut report, control.progress.as_ref()).await;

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
        for file in existing.values() {
            database.remove_file(&file.file_id).await?;
            report.removed += 1;
            if let Some(progress) = &control.progress {
                progress.removed();
            }
        }
        cleanup_extracted_cache(&data_dir, &database).await?;
    }

    Ok(report)
}

async fn cleanup_extracted_cache(data_dir: &Path, database: &Database) -> Result<()> {
    let referenced: HashSet<PathBuf> = database
        .list_cache_paths()
        .await?
        .into_iter()
        .map(PathBuf::from)
        .collect();
    let cache_dir = data_dir.join("cache/extracted");
    for entry in fs::read_dir(&cache_dir)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_file() && !referenced.contains(&path) {
            fs::remove_file(path)?;
        }
    }
    Ok(())
}

enum FileInspection {
    Changed(Box<FileJob>),
    Unchanged { file_id: String },
}

struct SeenFile {
    file_id: String,
    path: PathBuf,
}

struct FileJob {
    root: PathBuf,
    path: PathBuf,
    size: u64,
    modified_ns: u64,
    seen_at_ms: u64,
    pipeline_signature: String,
    targets: CapabilityState,
    existing_file_id: Option<String>,
    existing: Option<FileSummary>,
    source_changed: bool,
}

struct PreparedFile {
    path: PathBuf,
    content: String,
    candidates: Vec<TagCandidate>,
    text_chunks: Vec<TextChunk>,
    chunk_records: Vec<ChunkRecord>,
    record: FileRecord,
    targets: CapabilityState,
    body_ready: bool,
    chunks_pending: bool,
    identity_vector_pending: bool,
    body_vector_pending: bool,
    enrichment_pending: bool,
    existing_tags: Vec<String>,
}

struct PreparedTaskResult {
    path: PathBuf,
    result: Result<Option<PreparedFile>>,
}

struct FilePipeline<'a> {
    config: &'a Config,
    data_dir: &'a Path,
    embedding_enabled: bool,
}

struct PendingDatabaseWrite {
    path: PathBuf,
    record: FileRecord,
    chunk_records: Vec<ChunkRecord>,
    identity_embedding: Option<EmbeddingRecord>,
    chunk_embeddings: Vec<EmbeddingRecord>,
    chunks_pending: bool,
    identity_vector_pending: bool,
    body_vector_pending: bool,
    estimated_bytes: usize,
}

struct FileBatchWriter<'a> {
    database: &'a Database,
    max_records: usize,
    max_bytes: usize,
    flush_interval: Duration,
    pending: Vec<PendingDatabaseWrite>,
    pending_bytes: usize,
    last_flush: Instant,
}

impl<'a> FileBatchWriter<'a> {
    fn new(database: &'a Database, config: &IndexWriterConfig) -> Self {
        Self {
            database,
            max_records: config.batch_records,
            max_bytes: config.batch_bytes_mb.saturating_mul(1024 * 1024),
            flush_interval: Duration::from_millis(config.flush_interval_ms),
            pending: Vec::with_capacity(config.batch_records.min(4_096)),
            pending_bytes: 0,
            last_flush: Instant::now(),
        }
    }

    fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    fn time_until_flush(&self) -> Duration {
        self.flush_interval
            .saturating_sub(self.last_flush.elapsed())
    }

    async fn push(
        &mut self,
        write: PendingDatabaseWrite,
        report: &mut IndexReport,
        progress: Option<&ProgressTracker>,
    ) {
        let would_exceed_bytes = !self.pending.is_empty()
            && self.pending_bytes.saturating_add(write.estimated_bytes) > self.max_bytes;
        if self.pending.len() >= self.max_records
            || would_exceed_bytes
            || (!self.pending.is_empty() && self.last_flush.elapsed() >= self.flush_interval)
        {
            self.flush(report, progress).await;
        }

        self.pending_bytes = self.pending_bytes.saturating_add(write.estimated_bytes);
        self.pending.push(write);
        if self.pending.len() >= self.max_records || self.pending_bytes >= self.max_bytes {
            self.flush(report, progress).await;
        }
    }

    async fn flush(&mut self, report: &mut IndexReport, progress: Option<&ProgressTracker>) {
        if self.pending.is_empty() {
            return;
        }
        let pending = std::mem::take(&mut self.pending);
        self.pending_bytes = 0;
        self.last_flush = Instant::now();
        if let Some(progress) = progress {
            progress.database(&pending[0].path);
        }

        let records = pending
            .iter()
            .map(|write| write.record.clone())
            .collect::<Vec<_>>();
        match self.database.upsert_files(&records).await {
            Ok(()) => {
                for write in pending {
                    self.finish_write(write, false, report, progress).await;
                }
            }
            Err(batch_error) => {
                eprintln!(
                    "warning: database batch of {} file records failed; retrying records individually: {batch_error:#}",
                    pending.len()
                );
                for write in pending {
                    self.finish_write(write, true, report, progress).await;
                }
            }
        }
    }

    async fn finish_write(
        &self,
        write: PendingDatabaseWrite,
        retry_file_upsert: bool,
        report: &mut IndexReport,
        progress: Option<&ProgressTracker>,
    ) {
        let result = async {
            if retry_file_upsert {
                self.database.upsert_file(&write.record).await?;
            }
            if write.chunks_pending {
                self.database
                    .replace_chunks(&write.record.file_id, &write.chunk_records)
                    .await?;
            }
            if write.identity_vector_pending {
                self.database
                    .replace_identity_embedding(
                        &write.record.file_id,
                        write.identity_embedding.as_ref(),
                    )
                    .await?;
            }
            if write.body_vector_pending {
                self.database
                    .replace_chunk_embeddings(&write.record.file_id, &write.chunk_embeddings)
                    .await?;
            }
            Result::<()>::Ok(())
        }
        .await;

        match result {
            Ok(()) => {
                report.indexed += 1;
                if let Some(progress) = progress {
                    progress.indexed();
                }
            }
            Err(error) => {
                record_failure(report, &write.path, error);
                if let Some(progress) = progress {
                    progress.failed(true);
                }
            }
        }
    }
}

fn inspect_file(
    root: PathBuf,
    path: PathBuf,
    size: u64,
    modified_ns: u64,
    existing: Option<&FileScanState>,
    pipeline_signature: &str,
    targets: CapabilityState,
) -> Result<FileInspection> {
    let seen_at_ms = now_ms();
    let source_changed =
        existing.is_none_or(|file| file.size != size || file.modified_ns != modified_ns);
    if existing.is_some_and(|file| !source_changed && file.capabilities == targets) {
        let file = existing.expect("existing file was checked");
        return Ok(FileInspection::Unchanged {
            file_id: file.file_id.clone(),
        });
    }
    Ok(FileInspection::Changed(Box::new(FileJob {
        root,
        path,
        size,
        modified_ns,
        seen_at_ms,
        pipeline_signature: pipeline_signature.to_string(),
        targets,
        existing_file_id: existing.map(|file| file.file_id.clone()),
        existing: None,
        source_changed,
    })))
}

async fn hydrate_existing_files(
    database: &Database,
    priority_jobs: &mut [Box<FileJob>],
    backfill_jobs: &mut [Box<FileJob>],
    batch_size: usize,
) -> Result<()> {
    let file_ids = priority_jobs
        .iter()
        .chain(backfill_jobs.iter())
        .filter_map(|job| job.existing_file_id.clone())
        .collect::<Vec<_>>();
    let mut files = HashMap::with_capacity(file_ids.len());
    for batch in file_ids.chunks(batch_size) {
        for file in database.list_files_by_id(batch).await? {
            files.insert(file.file_id.clone(), file);
        }
    }
    for job in priority_jobs.iter_mut().chain(backfill_jobs.iter_mut()) {
        let Some(file_id) = &job.existing_file_id else {
            continue;
        };
        job.existing = Some(files.remove(file_id).with_context(|| {
            format!(
                "indexed file disappeared while hydrating scan state: {}",
                job.path.display()
            )
        })?);
    }
    Ok(())
}

async fn flush_seen_batch(
    database: &Database,
    batch: &mut Vec<SeenFile>,
    seen_at_ms: u64,
    report: &mut IndexReport,
    progress: Option<&ProgressTracker>,
) {
    if batch.is_empty() {
        return;
    }
    let file_ids = batch
        .iter()
        .map(|file| file.file_id.clone())
        .collect::<Vec<_>>();
    match database.mark_files_seen(&file_ids, seen_at_ms).await {
        Ok(()) => {
            report.unchanged += batch.len();
            if let Some(progress) = progress {
                progress.unchanged_by(batch.len());
            }
        }
        Err(error) => {
            let message = format!("{error:#}");
            for file in batch.iter() {
                report.failed += 1;
                report
                    .failures
                    .push(format!("{}: {message}", file.path.display()));
                if let Some(progress) = progress {
                    progress.failed(false);
                }
            }
        }
    }
    batch.clear();
}

async fn prepare_file(job: FileJob, config: &Config, data_dir: &Path) -> Result<PreparedFile> {
    let FileJob {
        root,
        path,
        size,
        modified_ns,
        seen_at_ms,
        pipeline_signature,
        targets,
        existing_file_id: _,
        existing,
        source_changed,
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

    let base_metadata = if !source_changed {
        existing
            .as_ref()
            .map(|file| ExtractedFile {
                content: String::new(),
                mime_type: file.mime_type.clone(),
                metadata: file.metadata.clone(),
                metadata_text: file.metadata_text.clone(),
                status: file.extraction_status.clone(),
                cache_extension: String::new(),
            })
            .unwrap_or_else(|| lightweight_metadata(&path, size, modified_ns))
    } else {
        lightweight_metadata(&path, size, modified_ns)
    };
    let mut extracted = base_metadata;
    let mut body_ready = false;
    let mut reused_cache_path = None;
    if config.index.body.enabled {
        let reusable = !source_changed
            && existing.as_ref().is_some_and(|file| {
                file.capabilities.body == targets.body
                    && !file.cache_path.is_empty()
                    && Path::new(&file.cache_path).exists()
            });
        if reusable {
            let file = existing
                .as_ref()
                .expect("reusable cache has an existing file");
            extracted.content = fs::read_to_string(&file.cache_path)?;
            reused_cache_path = Some(file.cache_path.clone());
            body_ready = true;
        } else {
            match extract_file(
                &path,
                &config.extraction,
                &config.index.body,
                size,
                modified_ns,
            )
            .await
            {
                Ok(body) => {
                    extracted = body;
                    body_ready = true;
                }
                Err(error) => {
                    eprintln!(
                        "warning: body extraction unavailable for {}: {error:#}",
                        path.display()
                    );
                    extracted.status = format!("body-error: {error:#}");
                }
            }
        }
    }
    let ExtractedFile {
        content,
        mime_type,
        metadata,
        metadata_text,
        status: extraction_status,
        cache_extension,
    } = extracted;
    let content_hash = if body_ready {
        sha256_text(&content)
    } else {
        String::new()
    };
    let cache_path = if let Some(cache_path) = reused_cache_path {
        cache_path
    } else if body_ready {
        let extension = if cache_extension.is_empty() {
            "txt"
        } else {
            &cache_extension
        };
        data_dir
            .join("cache/extracted")
            .join(format!("{content_hash}.{extension}"))
            .to_string_lossy()
            .into_owned()
    } else {
        String::new()
    };
    let text_chunks =
        if body_ready && (!targets.body_fts.is_empty() || !targets.body_vector.is_empty()) {
            chunks(&content, &config.chunking)
        } else {
            Vec::new()
        };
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
                fts_text: if !targets.body_fts.is_empty() {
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

    let previous = existing
        .as_ref()
        .map(|file| &file.capabilities)
        .cloned()
        .unwrap_or_default();
    let body_changed = source_changed || previous.body != targets.body;
    let chunks_pending = body_changed
        || previous.body_fts != targets.body_fts
        || previous.body_vector != targets.body_vector;
    let identity_vector_pending =
        source_changed || previous.identity_vector != targets.identity_vector;
    let body_vector_pending = body_changed || previous.body_vector != targets.body_vector;
    let enrichment_pending = source_changed || previous.enrichment != targets.enrichment;
    let mut capabilities = targets.clone();
    if identity_vector_pending && !targets.identity_vector.is_empty() {
        capabilities.identity_vector.clear();
    }
    if body_vector_pending && !targets.body_vector.is_empty() {
        capabilities.body_vector.clear();
    }
    if !body_ready {
        capabilities.body.clear();
        capabilities.body_fts.clear();
    }
    let record = FileRecord {
        file_id,
        root: root_string,
        path: path.to_string_lossy().into_owned(),
        relative_path: relative_string,
        name: file_name.clone(),
        name_fts: if targets.name_fts.is_empty() {
            String::new()
        } else {
            tokenize_for_fts(&file_name)
        },
        stem,
        extension,
        dir_path: dir_path.clone(),
        dir_fts: if targets.directory_fts.is_empty() {
            String::new()
        } else {
            tokenize_for_fts(&dir_path)
        },
        mime_type,
        size,
        modified_ns,
        content_hash,
        pipeline_signature,
        cache_path,
        metadata,
        metadata_text: metadata_text.clone(),
        metadata_fts: if targets.metadata_fts.is_empty() {
            String::new()
        } else {
            tokenize_for_fts(&metadata_text)
        },
        identity_text,
        tags: Vec::new(),
        chunk_count: chunk_records.len(),
        indexed_at_ms: 0,
        last_seen_at_ms: seen_at_ms,
        extraction_status,
        embedding_status: String::new(),
        enrichment_status: config.enrichment.mode.clone(),
        capabilities,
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
        targets,
        body_ready,
        chunks_pending,
        identity_vector_pending,
        body_vector_pending,
        enrichment_pending,
        existing_tags: existing.map(|file| file.tags).unwrap_or_default(),
    })
}

async fn finish_prepared(
    joined: std::result::Result<PreparedTaskResult, JoinError>,
    pipeline: &FilePipeline<'_>,
    embedder: &mut Option<FastEmbedProvider>,
    writer: &mut FileBatchWriter<'_>,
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
    match prepare_database_write(pipeline, prepared, embedder, progress).await {
        Ok(write) => writer.push(write, report, progress).await,
        Err(error) => {
            record_failure(report, &path, error);
            if let Some(progress) = progress {
                progress.failed(true);
            }
        }
    }
}

async fn prepare_database_write(
    pipeline: &FilePipeline<'_>,
    mut prepared: PreparedFile,
    embedder: &mut Option<FastEmbedProvider>,
    progress: Option<&ProgressTracker>,
) -> Result<PendingDatabaseWrite> {
    let config = pipeline.config;
    if prepared.body_ready && !prepared.record.cache_path.is_empty() {
        fs::write(&prepared.record.cache_path, &prepared.content)?;
    }
    let mut identity_embedding = None;
    let mut chunk_embeddings = Vec::new();
    let identity_build =
        prepared.identity_vector_pending && !prepared.targets.identity_vector.is_empty();
    let body_vector_build = prepared.body_vector_pending
        && !prepared.targets.body_vector.is_empty()
        && prepared.body_ready;
    let semantic_tagging = prepared.enrichment_pending
        && config.enrichment.mode == "embedding"
        && pipeline.embedding_enabled;
    let needs_provider = identity_build || body_vector_build || semantic_tagging;
    if needs_provider && let Some(progress) = progress {
        progress.embedding(&prepared.path, prepared.text_chunks.len());
    }
    if needs_provider && embedder.is_none() {
        *embedder = Some(FastEmbedProvider::load(
            &config.embedding,
            &pipeline.data_dir.join("models/fastembed"),
            true,
        )?);
    }
    let mut tags = prepared.existing_tags.clone();
    let embedding_status = if needs_provider {
        let provider = embedder.as_mut().expect("provider loaded when required");
        let vector_chunks: &[TextChunk] = if config.index.vector.body && prepared.body_ready {
            if body_vector_build {
                &prepared.text_chunks
            } else {
                &[]
            }
        } else {
            &[]
        };
        let candidate_count = if semantic_tagging {
            prepared.candidates.len()
        } else {
            0
        };
        let mut inputs = Vec::with_capacity(1 + vector_chunks.len() + candidate_count);
        inputs.push(prepared.record.identity_text.clone());
        inputs.extend(vector_chunks.iter().map(|chunk| chunk.text.clone()));
        if semantic_tagging {
            inputs.extend(
                prepared
                    .candidates
                    .iter()
                    .map(|candidate| candidate.value.clone()),
            );
        }
        let vectors = provider.embed(inputs)?;
        let chunk_end = 1 + vector_chunks.len();
        let document_vectors = &vectors[..chunk_end];
        let candidate_vectors = &vectors[chunk_end..];
        if semantic_tagging {
            tags = rank_with_embeddings(
                &prepared.candidates,
                candidate_vectors,
                document_vectors,
                provider.dimension(),
                config.enrichment.max_tags,
                config.enrichment.mmr_lambda,
            );
        }
        if identity_build {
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
            prepared.record.capabilities.identity_vector = prepared.targets.identity_vector.clone();
        }
        for (ordinal, (chunk, vector)) in
            vector_chunks.iter().zip(&vectors[1..chunk_end]).enumerate()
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
        if body_vector_build {
            prepared.record.capabilities.body_vector = prepared.targets.body_vector.clone();
        }
        "ok".to_string()
    } else {
        if prepared.enrichment_pending {
            tags = rank_lexical(&prepared.candidates, config.enrichment.max_tags);
        }
        if pipeline.embedding_enabled {
            "unchanged".to_string()
        } else {
            "disabled".to_string()
        }
    };

    let mut enrichment_status = config.enrichment.mode.clone();
    if prepared.enrichment_pending && should_enrich(&config.enrichment, tags.len()) {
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
    let estimated_bytes = serde_json::to_vec(&prepared.record)?.len();
    Ok(PendingDatabaseWrite {
        path: prepared.path,
        record: prepared.record,
        chunk_records: prepared.chunk_records,
        identity_embedding,
        chunk_embeddings,
        chunks_pending: prepared.chunks_pending,
        identity_vector_pending: prepared.identity_vector_pending,
        body_vector_pending: prepared.body_vector_pending,
        estimated_bytes,
    })
}

fn record_failure(report: &mut IndexReport, path: &Path, error: anyhow::Error) {
    report.failed += 1;
    report
        .failures
        .push(format!("{}: {error:#}", path.display()));
}

fn target_capabilities(config: &Config, path: &Path) -> Result<CapabilityState> {
    let body = if config.index.body.enabled {
        signature(&(
            "body-v2",
            &config.index.body,
            config.extraction.ocr,
            &config.extraction.ocr_languages,
            config.extraction.timeout_secs,
            path.extension()
                .map(|value| value.to_string_lossy().to_lowercase()),
        ))?
    } else {
        String::new()
    };
    let body_chunks =
        if config.index.body.enabled && (config.index.fulltext.body || config.index.vector.body) {
            signature(&("body-chunks-v1", &body, &config.chunking))?
        } else {
            String::new()
        };
    Ok(CapabilityState {
        metadata: "metadata-filesystem-v1".into(),
        name_fts: if config.index.fulltext.name {
            "name-fts-v1".into()
        } else {
            String::new()
        },
        directory_fts: if config.index.fulltext.directory {
            "directory-fts-v1".into()
        } else {
            String::new()
        },
        metadata_fts: if config.index.fulltext.metadata {
            "metadata-fts-v1".into()
        } else {
            String::new()
        },
        body: body.clone(),
        body_fts: if config.index.body.enabled && config.index.fulltext.body {
            body_chunks.clone()
        } else {
            String::new()
        },
        identity_vector: config
            .index
            .vector
            .identity
            .then(|| signature(&("identity-vector-v1", &config.embedding)))
            .transpose()?
            .unwrap_or_default(),
        body_vector: (config.index.body.enabled && config.index.vector.body)
            .then(|| signature(&("body-vector-v1", &body_chunks, &config.embedding)))
            .transpose()?
            .unwrap_or_default(),
        enrichment: signature(&(
            "enrichment-v1",
            &config.enrichment,
            config.index.body.enabled.then_some(&body),
        ))?,
    })
}

fn capability_signature(capabilities: &CapabilityState) -> Result<String> {
    signature(capabilities)
}

fn signature(value: &impl Serialize) -> Result<String> {
    Ok(sha256_text(&serde_json::to_string(value)?))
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
    paths: Vec<DiscoveredFile>,
    errors: Vec<String>,
}

struct DiscoveredFile {
    root: PathBuf,
    path: PathBuf,
    size: u64,
    modified_ns: u64,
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
            .git_exclude(true)
            .add_custom_ignore_filename(".bunignore");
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
            let path = path.to_path_buf();
            if seen.insert(path.clone()) {
                output.push(DiscoveredFile {
                    root: root.clone(),
                    path,
                    size: metadata.len(),
                    modified_ns: metadata_modified_ns(&metadata),
                });
                if let Some(progress) = &control.progress {
                    progress.discovered();
                }
            }
        }
    }
    output.sort_by(|left, right| left.path.cmp(&right.path));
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
        matches!(value.as_ref(), ".bunbup" | ".data" | ".bunignore")
            || excludes.iter().any(|excluded| excluded == &value)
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
        let original = target_capabilities(&config, Path::new("report.docx"))?;
        config.index.extraction_workers += 3;
        config.index.queue_capacity += 7;
        assert_eq!(
            target_capabilities(&config, Path::new("report.docx"))?,
            original
        );
        Ok(())
    }

    #[test]
    fn body_engine_changes_only_body_dependent_capabilities() -> Result<()> {
        let mut config = Config::default();
        config.index.body.enabled = true;
        let before = target_capabilities(&config, Path::new("report.docx"))?;
        config.index.body.engine = crate::config::BodyEngine::Anydoc;
        let after = target_capabilities(&config, Path::new("report.docx"))?;
        assert_ne!(before.body, after.body);
        assert_eq!(before.name_fts, after.name_fts);
        assert_eq!(before.identity_vector, after.identity_vector);
        Ok(())
    }

    #[test]
    fn body_settings_are_ignored_until_body_indexing_is_enabled() -> Result<()> {
        let mut config = Config::default();
        let metadata_only = target_capabilities(&config, Path::new("report.pdf"))?;
        config.extraction.ocr = true;
        config.extraction.ocr_languages = vec!["deu".into()];
        config.chunking.max_chars += 100;
        assert_eq!(
            target_capabilities(&config, Path::new("report.pdf"))?,
            metadata_only
        );

        config.index.body.enabled = true;
        assert_ne!(
            target_capabilities(&config, Path::new("report.pdf"))?,
            metadata_only
        );
        Ok(())
    }

    #[test]
    fn newly_enabled_vector_lane_is_scheduled_as_backfill() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let path = temporary.path().join("report.txt");
        fs::write(&path, "identity only")?;
        let metadata = fs::metadata(&path)?;
        let config = Config::default();
        let existing = FileScanState {
            file_id: "file-1".into(),
            path: path.to_string_lossy().into_owned(),
            size: metadata.len(),
            modified_ns: metadata_modified_ns(&metadata),
            capabilities: target_capabilities(&config, &path)?,
        };

        let mut vector_config = config;
        vector_config.index.vector.identity = true;
        let targets = target_capabilities(&vector_config, &path)?;
        let signature = capability_signature(&targets)?;
        let inspection = inspect_file(
            temporary.path().to_path_buf(),
            path,
            metadata.len(),
            metadata_modified_ns(&metadata),
            Some(&existing),
            &signature,
            targets,
        )?;

        let FileInspection::Changed(job) = inspection else {
            panic!("new vector lane must schedule backfill");
        };
        assert!(!job.source_changed);
        assert!(!job.targets.identity_vector.is_empty());
        Ok(())
    }
}
