use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use surrealdb::Surreal;
use surrealdb::engine::local::Db;
use surrealdb::types::{RecordId, SurrealValue, Value};
use surrealdb_core::{cnf::ConfigMap, kvs::Datastore, options::EngineOptions};
use tokio_util::sync::CancellationToken;

use crate::config::{StorageConfig, StorageEngine};
use crate::model::{
    ChunkRecord, EmbeddingRecord, FileRecord, FileScanState, FileSummary, StatusReport,
};

pub type Client = Surreal<Db>;

fn cache_config(block_cache_mb: usize) -> Result<ConfigMap> {
    let bytes = block_cache_mb
        .checked_mul(1024 * 1024)
        .filter(|bytes| *bytes > 0)
        .context("database block cache capacity must be positive and fit in bytes")?;
    Ok(ConfigMap::empty()
        .with_key_value("rocksdb_block_cache_size", bytes.to_string())
        .with_key_value("surrealkv_block_cache_capacity", bytes.to_string()))
}

// The 3.2.4 SDK does not expose storage-engine settings. Its path query parameters
// are prefixed with datastore_, which cannot set the engine-specific cache keys.
// Keep this adapter isolated and both SurrealDB crates pinned to the same version.
async fn open_embedded(
    path: &Path,
    engine: StorageEngine,
    block_cache_mb: usize,
) -> Result<Client> {
    let datastore = Datastore::builder()
        .with_config(cache_config(block_cache_mb)?)
        .build_with_path(&format!("{}:{}", engine.as_str(), path.display()))
        .await?;
    let startup = async {
        datastore.check_version().await?;
        datastore.bootstrap().await
    }
    .await;
    if let Err(error) = startup {
        let _ = datastore.shutdown().await;
        return Err(error);
    }
    Ok(Surreal::unstable_from_datastore(
        CancellationToken::new(),
        Arc::new(datastore),
        None,
        EngineOptions::default(),
    )
    .await?)
}

#[derive(Clone)]
pub struct Database {
    pub client: Client,
    pub generation: String,
    pub engine: StorageEngine,
}

impl Database {
    pub async fn open_active(data_dir: &Path, lock_timeout_secs: u64) -> Result<Self> {
        Self::open_active_with_cache(
            data_dir,
            lock_timeout_secs,
            StorageConfig::default().block_cache_mb,
        )
        .await
    }

    pub async fn open_active_with_cache(
        data_dir: &Path,
        lock_timeout_secs: u64,
        block_cache_mb: usize,
    ) -> Result<Self> {
        let generation = active_generation(data_dir)?;
        Self::open_generation(data_dir, &generation, lock_timeout_secs, block_cache_mb).await
    }

    pub async fn open_or_create_active(
        data_dir: &Path,
        lock_timeout_secs: u64,
        preferred_engine: StorageEngine,
    ) -> Result<Self> {
        Self::open_or_create_active_with_cache(
            data_dir,
            lock_timeout_secs,
            preferred_engine,
            StorageConfig::default().block_cache_mb,
        )
        .await
    }

    pub async fn open_or_create_active_with_cache(
        data_dir: &Path,
        lock_timeout_secs: u64,
        preferred_engine: StorageEngine,
        block_cache_mb: usize,
    ) -> Result<Self> {
        let generation = ensure_active_generation(data_dir, preferred_engine)?;
        Self::open_generation(data_dir, &generation, lock_timeout_secs, block_cache_mb).await
    }

    pub async fn create_generation(data_dir: &Path, engine: StorageEngine) -> Result<Self> {
        fs::create_dir_all(data_dir.join("generations"))?;
        let generation = format!("gen-{}", now_ms());
        write_generation_engine(data_dir, &generation, engine)?;
        Self::open_generation(
            data_dir,
            &generation,
            0,
            StorageConfig::default().block_cache_mb,
        )
        .await
    }

    async fn open_generation(
        data_dir: &Path,
        generation: &str,
        lock_timeout_secs: u64,
        block_cache_mb: usize,
    ) -> Result<Self> {
        let engine = generation_engine(data_dir, generation)?;
        let db_path = generation_db_path(data_dir, generation);
        fs::create_dir_all(&db_path)?;
        let started = Instant::now();
        let timeout = Duration::from_secs(lock_timeout_secs);
        let client = loop {
            let result = open_embedded(&db_path, engine, block_cache_mb).await;
            match result {
                Ok(client) => break client,
                Err(error) if database_is_locked(&error) && started.elapsed() < timeout => {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!(
                            "cannot open embedded SurrealDB {} generation after waiting {}s",
                            engine.as_str(),
                            started.elapsed().as_secs()
                        )
                    });
                }
            }
        };
        client.use_ns("bunbup").use_db("main").await?;
        let database = Self {
            client,
            generation: generation.to_string(),
            engine,
        };
        database.ensure_schema().await?;
        eprintln!(
            "database opened: engine={} block_cache={} MiB generation={}",
            engine.as_str(),
            block_cache_mb,
            generation
        );
        Ok(database)
    }

    async fn ensure_schema(&self) -> Result<()> {
        let schema = r#"
            DEFINE ANALYZER IF NOT EXISTS bunbup_analyzer
                TOKENIZERS blank, class, camel, punct
                FILTERS lowercase;

            DEFINE INDEX IF NOT EXISTS file_path_unique ON TABLE file FIELDS path UNIQUE;
            DEFINE INDEX IF NOT EXISTS file_name_fts ON TABLE file FIELDS name_fts
                FULLTEXT ANALYZER bunbup_analyzer BM25 HIGHLIGHTS;
            DEFINE INDEX IF NOT EXISTS file_dir_fts ON TABLE file FIELDS dir_fts
                FULLTEXT ANALYZER bunbup_analyzer BM25 HIGHLIGHTS;
            DEFINE INDEX IF NOT EXISTS file_metadata_fts ON TABLE file FIELDS metadata_fts
                FULLTEXT ANALYZER bunbup_analyzer BM25 HIGHLIGHTS;
            DEFINE INDEX IF NOT EXISTS chunk_text_fts ON TABLE chunk FIELDS fts_text
                FULLTEXT ANALYZER bunbup_analyzer BM25 HIGHLIGHTS;
            DEFINE INDEX IF NOT EXISTS identity_vector_hnsw ON TABLE identity_embedding FIELDS vector
                HNSW DIMENSION 384 TYPE F32 DIST COSINE;
            DEFINE INDEX IF NOT EXISTS chunk_vector_hnsw ON TABLE chunk_embedding FIELDS vector
                HNSW DIMENSION 384 TYPE F32 DIST COSINE;
        "#;
        self.client.query(schema).await?.check()?;
        Ok(())
    }

    pub async fn upsert_file(&self, file: &FileRecord) -> Result<()> {
        let _: Option<Value> = self
            .client
            .upsert(RecordId::new("file", file.file_id.clone()))
            .content(file.clone())
            .await?;
        Ok(())
    }

    pub async fn upsert_files(&self, files: &[FileRecord]) -> Result<()> {
        if files.is_empty() {
            return Ok(());
        }
        self.client
            .query(
                "FOR $file IN $files { \
                    UPSERT type::record('file', $file.file_id) CONTENT $file; \
                 };",
            )
            .bind(("files", files.to_vec()))
            .await?
            .check()?;
        Ok(())
    }

    pub async fn replace_file_children(
        &self,
        file_id: &str,
        chunks: &[ChunkRecord],
        identity_embedding: Option<&EmbeddingRecord>,
        chunk_embeddings: &[EmbeddingRecord],
    ) -> Result<()> {
        self.client
            .query(
                "DELETE chunk WHERE file_id = $file_id; \
                 DELETE identity_embedding WHERE file_id = $file_id; \
                 DELETE chunk_embedding WHERE file_id = $file_id;",
            )
            .bind(("file_id", file_id.to_string()))
            .await?
            .check()?;

        for chunk in chunks {
            let _: Option<Value> = self
                .client
                .upsert(RecordId::new("chunk", chunk.chunk_id.clone()))
                .content(chunk.clone())
                .await?;
        }
        if let Some(embedding) = identity_embedding {
            let _: Option<Value> = self
                .client
                .upsert(RecordId::new(
                    "identity_embedding",
                    embedding.embedding_id.clone(),
                ))
                .content(embedding.clone())
                .await?;
        }
        for embedding in chunk_embeddings {
            let _: Option<Value> = self
                .client
                .upsert(RecordId::new(
                    "chunk_embedding",
                    embedding.embedding_id.clone(),
                ))
                .content(embedding.clone())
                .await?;
        }
        Ok(())
    }

    pub async fn replace_chunks(&self, file_id: &str, chunks: &[ChunkRecord]) -> Result<()> {
        self.client
            .query("DELETE chunk WHERE file_id = $file_id")
            .bind(("file_id", file_id.to_string()))
            .await?
            .check()?;
        for chunk in chunks {
            let _: Option<Value> = self
                .client
                .upsert(RecordId::new("chunk", chunk.chunk_id.clone()))
                .content(chunk.clone())
                .await?;
        }
        Ok(())
    }

    pub async fn replace_identity_embedding(
        &self,
        file_id: &str,
        embedding: Option<&EmbeddingRecord>,
    ) -> Result<()> {
        self.client
            .query("DELETE identity_embedding WHERE file_id = $file_id")
            .bind(("file_id", file_id.to_string()))
            .await?
            .check()?;
        if let Some(embedding) = embedding {
            let _: Option<Value> = self
                .client
                .upsert(RecordId::new(
                    "identity_embedding",
                    embedding.embedding_id.clone(),
                ))
                .content(embedding.clone())
                .await?;
        }
        Ok(())
    }

    pub async fn replace_chunk_embeddings(
        &self,
        file_id: &str,
        embeddings: &[EmbeddingRecord],
    ) -> Result<()> {
        self.client
            .query("DELETE chunk_embedding WHERE file_id = $file_id")
            .bind(("file_id", file_id.to_string()))
            .await?
            .check()?;
        for embedding in embeddings {
            let _: Option<Value> = self
                .client
                .upsert(RecordId::new(
                    "chunk_embedding",
                    embedding.embedding_id.clone(),
                ))
                .content(embedding.clone())
                .await?;
        }
        Ok(())
    }

    pub async fn remove_file(&self, file_id: &str) -> Result<()> {
        self.client
            .query(
                "DELETE chunk WHERE file_id = $file_id; \
                 DELETE identity_embedding WHERE file_id = $file_id; \
                 DELETE chunk_embedding WHERE file_id = $file_id; \
                 DELETE type::record('file', $file_id);",
            )
            .bind(("file_id", file_id.to_string()))
            .await?
            .check()?;
        Ok(())
    }

    pub async fn mark_files_seen(&self, file_ids: &[String], seen_at_ms: u64) -> Result<()> {
        if file_ids.is_empty() {
            return Ok(());
        }
        let record_ids = file_ids
            .iter()
            .map(|file_id| RecordId::new("file", file_id.clone()))
            .collect::<Vec<_>>();
        self.client
            .query("UPDATE $record_ids SET last_seen_at_ms = $seen_at_ms RETURN NONE;")
            .bind(("record_ids", record_ids))
            .bind(("seen_at_ms", seen_at_ms))
            .await?
            .check()?;
        Ok(())
    }

    pub async fn list_files(&self) -> Result<Vec<FileSummary>> {
        let mut response = self
            .client
            .query(
                "SELECT file_id, path, name, tags, mime_type, metadata, metadata_text, extraction_status, cache_path, content_hash, pipeline_signature, size, modified_ns, capabilities, last_seen_at_ms FROM file",
            )
            .await?;
        Ok(response.take(0)?)
    }

    pub async fn list_files_page(&self, offset: usize, limit: usize) -> Result<Vec<FileSummary>> {
        let mut response = self
            .client
            .query(
                "SELECT file_id, path, name, tags, mime_type, metadata, metadata_text, \
                    extraction_status, cache_path, content_hash, pipeline_signature, size, \
                    modified_ns, capabilities, last_seen_at_ms FROM file \
                 ORDER BY path START $offset LIMIT $limit",
            )
            .bind(("offset", offset))
            .bind(("limit", limit))
            .await?;
        Ok(response.take(0)?)
    }

    pub async fn list_file_scan_states(&self) -> Result<Vec<FileScanState>> {
        let mut response = self
            .client
            .query("SELECT file_id, path, size, modified_ns, capabilities FROM file")
            .await?;
        Ok(response.take(0)?)
    }

    pub async fn list_files_by_id(&self, file_ids: &[String]) -> Result<Vec<FileSummary>> {
        if file_ids.is_empty() {
            return Ok(Vec::new());
        }
        let record_ids = file_ids
            .iter()
            .map(|file_id| RecordId::new("file", file_id.clone()))
            .collect::<Vec<_>>();
        let mut response = self
            .client
            .query(
                "SELECT file_id, path, name, tags, mime_type, metadata, metadata_text, \
                    extraction_status, cache_path, content_hash, pipeline_signature, size, \
                    modified_ns, capabilities, last_seen_at_ms \
                 FROM file WHERE id IN $record_ids",
            )
            .bind(("record_ids", record_ids))
            .await?;
        Ok(response.take(0)?)
    }

    pub async fn list_cache_paths(&self) -> Result<Vec<String>> {
        let mut response = self
            .client
            .query("SELECT VALUE cache_path FROM file WHERE cache_path != ''")
            .await?;
        Ok(response.take(0)?)
    }

    pub async fn get_file(&self, file_id: &str) -> Result<Option<FileSummary>> {
        let file: Option<FileSummary> = self
            .client
            .select(RecordId::new("file", file_id.to_string()))
            .await?;
        Ok(file)
    }

    pub async fn status(&self) -> Result<StatusReport> {
        Ok(StatusReport {
            generation: self.generation.clone(),
            storage_engine: self.engine.as_str().to_string(),
            files: self.count("file").await?,
            chunks: self.count("chunk").await?,
            identity_embeddings: self.count("identity_embedding").await?,
            content_embeddings: self.count("chunk_embedding").await?,
        })
    }

    async fn count(&self, table: &str) -> Result<usize> {
        #[derive(Deserialize, SurrealValue)]
        struct Count {
            count: usize,
        }
        let query = format!("SELECT count() AS count FROM {table} GROUP ALL");
        let mut response = self.client.query(query).await?;
        let rows: Vec<Count> = response.take(0)?;
        Ok(rows.first().map(|row| row.count).unwrap_or(0))
    }
}

fn database_is_locked(error: &impl std::fmt::Display) -> bool {
    let message = error.to_string().to_ascii_lowercase();
    message.contains("lock")
        && (message.contains("another process")
            || message.contains("resource temporarily unavailable")
            || message.contains("no locks available"))
}

pub fn promote_generation(data_dir: &Path, generation: &str) -> Result<()> {
    let generation_path = generation_db_path(data_dir, generation);
    if !generation_path.exists() {
        bail!("generation does not exist: {generation}");
    }
    fs::create_dir_all(data_dir)?;
    let temporary = data_dir.join("ACTIVE.tmp");
    fs::write(&temporary, generation)?;
    fs::rename(&temporary, data_dir.join("ACTIVE"))?;
    Ok(())
}

pub fn active_generation(data_dir: &Path) -> Result<String> {
    let path = data_dir.join("ACTIVE");
    let generation = fs::read_to_string(&path)
        .with_context(|| format!("no active index; run `bunbup index` ({})", path.display()))?;
    Ok(generation.trim().to_string())
}

fn ensure_active_generation(data_dir: &Path, engine: StorageEngine) -> Result<String> {
    match active_generation(data_dir) {
        Ok(generation) => Ok(generation),
        Err(_) => {
            fs::create_dir_all(data_dir.join("generations"))?;
            let generation = format!("gen-{}", now_ms());
            write_generation_engine(data_dir, &generation, engine)?;
            fs::create_dir_all(generation_db_path(data_dir, &generation))?;
            promote_generation(data_dir, &generation)?;
            Ok(generation)
        }
    }
}

fn generation_engine(data_dir: &Path, generation: &str) -> Result<StorageEngine> {
    let path = generation_engine_path(data_dir, generation);
    if !path.exists() {
        // Generations created before engine markers were introduced used SurrealKV.
        return Ok(StorageEngine::SurrealKv);
    }
    let value = fs::read_to_string(&path)
        .with_context(|| format!("cannot read storage engine marker {}", path.display()))?;
    value.trim().parse().with_context(|| {
        format!(
            "invalid storage engine marker {}: {:?}",
            path.display(),
            value.trim()
        )
    })
}

fn write_generation_engine(data_dir: &Path, generation: &str, engine: StorageEngine) -> Result<()> {
    let path = generation_engine_path(data_dir, generation);
    let parent = path
        .parent()
        .with_context(|| format!("generation marker has no parent: {}", path.display()))?;
    fs::create_dir_all(parent)?;
    let temporary = parent.join("ENGINE.tmp");
    fs::write(&temporary, engine.as_str())?;
    fs::rename(&temporary, path)?;
    Ok(())
}

fn generation_engine_path(data_dir: &Path, generation: &str) -> PathBuf {
    data_dir.join("generations").join(generation).join("ENGINE")
}

fn generation_db_path(data_dir: &Path, generation: &str) -> PathBuf {
    data_dir.join("generations").join(generation).join("db")
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn configured_engines_can_write_and_reopen() -> Result<()> {
        for engine in [StorageEngine::RocksDb, StorageEngine::SurrealKv] {
            let temporary = tempfile::tempdir()?;
            let database =
                Database::open_or_create_active_with_cache(temporary.path(), 0, engine, 32).await?;
            database
                .client
                .query("CREATE cache_probe:one SET value = 42")
                .await?
                .check()?;
            drop(database);
            let reopened = Database::open_active_with_cache(temporary.path(), 5, 16).await?;
            let mut response = reopened
                .client
                .query("SELECT VALUE value FROM cache_probe:one")
                .await?;
            let values: Vec<i64> = response.take(0)?;
            assert_eq!(values, vec![42]);
        }
        Ok(())
    }

    #[test]
    fn legacy_generation_without_marker_uses_surreal_kv() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let generation = "gen-legacy";
        fs::create_dir_all(generation_db_path(temporary.path(), generation))?;
        assert_eq!(
            generation_engine(temporary.path(), generation)?,
            StorageEngine::SurrealKv
        );
        Ok(())
    }

    #[test]
    fn generation_engine_marker_is_round_tripped() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let generation = "gen-rocks";
        write_generation_engine(temporary.path(), generation, StorageEngine::RocksDb)?;
        assert_eq!(
            generation_engine(temporary.path(), generation)?,
            StorageEngine::RocksDb
        );
        assert_eq!(
            fs::read_to_string(generation_engine_path(temporary.path(), generation))?,
            "rocksdb"
        );
        Ok(())
    }

    #[tokio::test]
    async fn refreshes_multiple_seen_timestamps_with_one_query() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let database =
            Database::open_or_create_active(temporary.path(), 0, StorageEngine::SurrealKv).await?;
        database
            .client
            .query(
                "CREATE file:one SET last_seen_at_ms = 1; \
                 CREATE file:two SET last_seen_at_ms = 2;",
            )
            .await?
            .check()?;

        database
            .mark_files_seen(&["one".to_string(), "two".to_string()], 42)
            .await?;
        let mut response = database
            .client
            .query("SELECT VALUE last_seen_at_ms FROM file ORDER BY last_seen_at_ms")
            .await?
            .check()?;
        let timestamps: Vec<u64> = response.take(0)?;
        assert_eq!(timestamps, [42, 42]);
        Ok(())
    }

    fn file_record(file_id: &str, path: &str, name: &str) -> FileRecord {
        FileRecord {
            file_id: file_id.into(),
            root: "/tmp".into(),
            path: path.into(),
            relative_path: name.into(),
            name: name.into(),
            name_fts: name.into(),
            stem: name.into(),
            extension: "txt".into(),
            dir_path: "/tmp".into(),
            dir_fts: "tmp".into(),
            mime_type: "text/plain".into(),
            size: 1,
            modified_ns: 1,
            content_hash: String::new(),
            pipeline_signature: "metadata".into(),
            cache_path: String::new(),
            metadata: serde_json::json!({"size": 1}),
            metadata_text: "size 1".into(),
            metadata_fts: "size 1".into(),
            identity_text: name.into(),
            tags: Vec::new(),
            chunk_count: 0,
            indexed_at_ms: 1,
            last_seen_at_ms: 1,
            extraction_status: "metadata-only".into(),
            embedding_status: "disabled".into(),
            enrichment_status: "lexical".into(),
            capabilities: Default::default(),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bulk_upsert_inserts_and_updates_file_records() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let database =
            Database::open_or_create_active(temporary.path(), 0, StorageEngine::SurrealKv).await?;
        let first = file_record("one", "/tmp/one.txt", "one.txt");
        let second = file_record("two", "/tmp/two.txt", "two.txt");

        database.upsert_files(&[first.clone(), second]).await?;
        assert_eq!(database.count("file").await?, 2);

        let mut updated = first;
        updated.name = "renamed.txt".into();
        updated.name_fts = "renamed txt".into();
        database.upsert_files(&[updated]).await?;
        assert_eq!(database.count("file").await?, 2);
        assert_eq!(
            database.get_file("one").await?.map(|file| file.name),
            Some("renamed.txt".into())
        );
        let mut response = database
            .client
            .query(
                "SELECT file_id, search::score(0) AS score FROM file \
                 WHERE name_fts @0@ $query ORDER BY score DESC",
            )
            .bind(("query", "renamed"))
            .await?
            .check()?;
        let matches: Vec<Value> = response.take(0)?;
        assert_eq!(matches.len(), 1);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn waits_for_another_process_style_database_lock() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let first =
            Database::open_or_create_active(temporary.path(), 0, StorageEngine::SurrealKv).await?;
        let path = temporary.path().to_path_buf();
        let started = Instant::now();
        let waiting = tokio::spawn(async move { Database::open_active(&path, 2).await });

        std::thread::sleep(Duration::from_millis(300));
        drop(first);
        let second = waiting.await??;

        assert!(started.elapsed() >= Duration::from_millis(250));
        drop(second);
        Ok(())
    }
}
