use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

pub const CONFIG_VERSION: u32 = 1;

#[derive(Debug, Clone)]
pub struct ProjectContext {
    pub root: PathBuf,
    data_dir_override: Option<PathBuf>,
}

impl ProjectContext {
    pub fn new(root: PathBuf, data_dir_override: Option<PathBuf>) -> Result<Self> {
        let root = if root.exists() {
            root.canonicalize()
                .with_context(|| format!("cannot resolve project directory {}", root.display()))?
        } else {
            bail!("project directory does not exist: {}", root.display());
        };
        Ok(Self {
            root,
            data_dir_override,
        })
    }

    pub fn config_path(&self) -> PathBuf {
        self.root.join(".bunbup/config.toml")
    }

    pub fn load_config(&self) -> Result<Config> {
        let path = self.config_path();
        let mut config = if path.exists() {
            let content = fs::read_to_string(&path)
                .with_context(|| format!("cannot read {}", path.display()))?;
            toml::from_str(&content).with_context(|| format!("invalid {}", path.display()))?
        } else {
            Config::default()
        };
        self.apply_runtime_overrides(&mut config);
        config.validate()?;
        Ok(config)
    }

    pub fn default_config(&self) -> Config {
        let mut config = Config::default();
        config.sources.roots = vec![self.default_source_root()];
        self.apply_runtime_overrides(&mut config);
        config
    }

    fn default_source_root(&self) -> PathBuf {
        if self.root.join("raw").is_dir() {
            PathBuf::from("raw")
        } else {
            PathBuf::from(".")
        }
    }

    fn apply_runtime_overrides(&self, config: &mut Config) {
        if let Some(path) = &self.data_dir_override {
            config.storage.data_dir = path.clone();
        }
    }

    pub fn data_dir(&self, config: &Config) -> PathBuf {
        resolve_path(&self.root, &config.storage.data_dir)
    }

    pub fn source_roots(&self, config: &Config, overrides: &[PathBuf]) -> Vec<PathBuf> {
        let configured = if overrides.is_empty() {
            &config.sources.roots
        } else {
            overrides
        };
        let mut roots: Vec<PathBuf> = configured
            .iter()
            .map(|path| resolve_path(&self.root, path))
            .filter(|path| path.exists())
            .collect();
        roots.sort();
        roots.dedup();
        roots
    }
}

fn resolve_path(root: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub version: u32,
    pub storage: StorageConfig,
    pub sources: SourcesConfig,
    pub index: IndexConfig,
    pub extraction: ExtractionSettings,
    pub chunking: ChunkingConfig,
    pub embedding: EmbeddingConfig,
    pub enrichment: EnrichmentConfig,
    pub search: SearchConfig,
    pub watch: WatchConfig,
    pub services: ServicesConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            version: CONFIG_VERSION,
            storage: StorageConfig::default(),
            sources: SourcesConfig::default(),
            index: IndexConfig::default(),
            extraction: ExtractionSettings::default(),
            chunking: ChunkingConfig::default(),
            embedding: EmbeddingConfig::default(),
            enrichment: EnrichmentConfig::default(),
            search: SearchConfig::default(),
            watch: WatchConfig::default(),
            services: ServicesConfig::default(),
        }
    }
}

impl Config {
    pub fn validate(&self) -> Result<()> {
        if self.version != CONFIG_VERSION {
            bail!(
                "unsupported config version {}, expected {}",
                self.version,
                CONFIG_VERSION
            );
        }
        if self.embedding.dimension != 384 {
            bail!("all-MiniLM-L6-v2 requires embedding.dimension = 384");
        }
        if self.storage.generation_retention == 0 {
            bail!("storage.generation_retention must be greater than zero");
        }
        if self.storage.write_batch_size == 0 {
            bail!("storage.write_batch_size must be greater than zero");
        }
        if self.storage.block_cache_mb == 0
            || self
                .storage
                .block_cache_mb
                .checked_mul(1024 * 1024)
                .is_none()
        {
            bail!("storage.block_cache_mb must be positive and fit in bytes");
        }
        if self.services.session_idle_ttl_secs == 0
            || std::time::Instant::now()
                .checked_add(std::time::Duration::from_secs(
                    self.services.session_idle_ttl_secs,
                ))
                .is_none()
        {
            bail!("services.session_idle_ttl_secs must be positive and fit in a timer");
        }
        if self.services.max_sessions == 0
            || self.services.max_sessions > tokio::sync::Semaphore::MAX_PERMITS
        {
            bail!("services.max_sessions must be positive and within the semaphore capacity");
        }
        if self.sources.max_file_size_mb == 0 {
            bail!("sources.max_file_size_mb must be greater than zero");
        }
        if self.extraction.timeout_secs == 0 {
            bail!("extraction.timeout_secs must be greater than zero");
        }
        if self.chunking.max_chars == 0 {
            bail!("chunking.max_chars must be greater than zero");
        }
        if self.chunking.overlap_chars >= self.chunking.max_chars {
            bail!("chunking.overlap_chars must be smaller than max_chars");
        }
        if self.embedding.batch_size == 0 {
            bail!("embedding.batch_size must be greater than zero");
        }
        if self.index.extraction_workers == 0 {
            bail!("index.extraction_workers must be greater than zero");
        }
        if self.index.writer.batch_records == 0 {
            bail!("index.writer.batch_records must be greater than zero");
        }
        if self.index.writer.batch_bytes_mb == 0 {
            bail!("index.writer.batch_bytes_mb must be greater than zero");
        }
        if self.index.writer.flush_interval_ms == 0 {
            bail!("index.writer.flush_interval_ms must be greater than zero");
        }
        if (self.index.fulltext.body || self.index.vector.body) && !self.index.body.enabled {
            bail!("body full-text/vector indexing requires index.body.enabled = true");
        }
        if self.search.fulltext.name && !self.index.fulltext.name
            || self.search.fulltext.directory && !self.index.fulltext.directory
            || self.search.fulltext.metadata && !self.index.fulltext.metadata
            || self.search.fulltext.body && !self.index.fulltext.body
        {
            bail!("full-text search lanes require their matching index.fulltext lanes");
        }
        if self.search.vector.identity && !self.index.vector.identity
            || self.search.vector.body && !self.index.vector.body
        {
            bail!("vector search lanes require their matching index.vector lanes");
        }
        if (self.search.body_enabled || self.search.grep_body) && !self.index.body.enabled {
            bail!("body retrieval requires index.body.enabled = true");
        }
        if !matches!(self.enrichment.mode.as_str(), "embedding" | "lexical") {
            bail!("enrichment.mode must be embedding or lexical");
        }
        if self.enrichment.max_tags == 0
            || self.enrichment.candidate_limit < self.enrichment.max_tags
        {
            bail!("enrichment.candidate_limit must be at least max_tags > 0");
        }
        if !(0.0..=1.0).contains(&self.enrichment.mmr_lambda) {
            bail!("enrichment.mmr_lambda must be between 0 and 1");
        }
        if !matches!(
            self.enrichment.llm_policy.as_str(),
            "never" | "fallback" | "always"
        ) {
            bail!("enrichment.llm_policy must be never, fallback or always");
        }
        if self.enrichment.llm_provider != "ollama" {
            bail!("only the ollama LLM provider is currently supported");
        }
        if self.enrichment.llm_model.trim().is_empty() {
            bail!("enrichment.llm_model must not be empty");
        }
        if !(self.enrichment.llm_endpoint.starts_with("http://")
            || self.enrichment.llm_endpoint.starts_with("https://"))
        {
            bail!("enrichment.llm_endpoint must be an HTTP(S) URL");
        }
        if self.enrichment.llm_timeout_secs == 0 || self.enrichment.llm_max_content_chars == 0 {
            bail!("LLM timeout and content limit must be greater than zero");
        }
        if self.search.rrf_k <= 0.0 || self.search.semantic_candidates == 0 {
            bail!("search.rrf_k and semantic_candidates must be greater than zero");
        }
        if self.watch.interval_secs == 0 {
            bail!("watch.interval_secs must be greater than zero");
        }
        if self.services.port == 0 {
            bail!("services.port must be greater than zero");
        }
        Ok(())
    }

    pub fn write(&self, path: &Path, force: bool) -> Result<()> {
        if path.exists() && !force {
            bail!("configuration already exists: {}", path.display());
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, toml::to_string_pretty(self)?)?;
        Ok(())
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let parent = path
            .parent()
            .with_context(|| format!("configuration path has no parent: {}", path.display()))?;
        fs::create_dir_all(parent)?;
        let temporary = parent.join("config.toml.tmp");
        fs::write(&temporary, toml::to_string_pretty(self)?)?;
        fs::rename(&temporary, path)?;
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WatchConfig {
    pub interval_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct IndexConfig {
    pub fulltext: FulltextLanes,
    pub vector: VectorLanes,
    pub body: BodyIndexConfig,
    pub writer: IndexWriterConfig,
    pub extraction_workers: usize,
    pub queue_capacity: usize,
}

impl Default for IndexConfig {
    fn default() -> Self {
        Self {
            fulltext: FulltextLanes::default(),
            vector: VectorLanes::default(),
            body: BodyIndexConfig::default(),
            writer: IndexWriterConfig::default(),
            extraction_workers: default_extraction_workers(),
            queue_capacity: 2,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct IndexWriterConfig {
    pub batch_records: usize,
    pub batch_bytes_mb: usize,
    pub flush_interval_ms: u64,
}

impl Default for IndexWriterConfig {
    fn default() -> Self {
        Self {
            batch_records: 1_000,
            batch_bytes_mb: 16,
            flush_interval_ms: 500,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct FulltextLanes {
    pub name: bool,
    pub directory: bool,
    pub metadata: bool,
    pub body: bool,
}

impl Default for FulltextLanes {
    fn default() -> Self {
        Self {
            name: true,
            directory: true,
            metadata: true,
            body: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct VectorLanes {
    pub identity: bool,
    pub body: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct BodyIndexConfig {
    pub enabled: bool,
    pub engine: BodyEngine,
    pub fallback: bool,
}

impl Default for BodyIndexConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            engine: BodyEngine::Xberg,
            fallback: true,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum BodyEngine {
    #[default]
    Xberg,
    Anydoc,
}

impl FromStr for BodyEngine {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        match value.to_ascii_lowercase().as_str() {
            "xberg" => Ok(Self::Xberg),
            "anydoc" => Ok(Self::Anydoc),
            _ => bail!("body.engine must be xberg or anydoc"),
        }
    }
}

fn default_extraction_workers() -> usize {
    std::thread::available_parallelism()
        .map(|parallelism| (parallelism.get() / 2).clamp(1, 4))
        .unwrap_or(2)
}

impl Default for WatchConfig {
    fn default() -> Self {
        Self { interval_secs: 60 }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct StorageConfig {
    pub data_dir: PathBuf,
    pub engine: StorageEngine,
    pub generation_retention: usize,
    pub lock_timeout_secs: u64,
    pub write_batch_size: usize,
    pub block_cache_mb: usize,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            data_dir: PathBuf::from(".bunbup/data"),
            engine: StorageEngine::RocksDb,
            generation_retention: 2,
            lock_timeout_secs: 30,
            write_batch_size: 1_000,
            block_cache_mb: 1_024,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum StorageEngine {
    #[default]
    RocksDb,
    SurrealKv,
}

impl StorageEngine {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RocksDb => "rocksdb",
            Self::SurrealKv => "surrealkv",
        }
    }
}

impl FromStr for StorageEngine {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        match value.to_ascii_lowercase().as_str() {
            "rocksdb" | "rocks" => Ok(Self::RocksDb),
            "surrealkv" | "surreal" => Ok(Self::SurrealKv),
            _ => bail!("storage.engine must be rocksdb or surrealkv"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SourcesConfig {
    pub roots: Vec<PathBuf>,
    pub include_hidden: bool,
    pub follow_symlinks: bool,
    pub max_file_size_mb: u64,
    pub exclude: Vec<String>,
}

impl Default for SourcesConfig {
    fn default() -> Self {
        Self {
            roots: vec![PathBuf::from(".")],
            include_hidden: false,
            follow_symlinks: false,
            max_file_size_mb: 128,
            exclude: vec![
                ".data".into(),
                ".bunbup".into(),
                ".bunignore".into(),
                ".git".into(),
                "target".into(),
                "node_modules".into(),
            ],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ExtractionSettings {
    pub ocr: bool,
    pub ocr_languages: Vec<String>,
    pub timeout_secs: u64,
    pub audio: bool,
    pub video: bool,
}

impl Default for ExtractionSettings {
    fn default() -> Self {
        Self {
            ocr: false,
            ocr_languages: vec!["chi_sim".into(), "eng".into()],
            timeout_secs: 120,
            audio: false,
            video: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ChunkingConfig {
    pub max_chars: usize,
    pub overlap_chars: usize,
}

impl Default for ChunkingConfig {
    fn default() -> Self {
        Self {
            max_chars: 700,
            overlap_chars: 100,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EmbeddingConfig {
    pub provider: String,
    pub model: String,
    pub variant: String,
    pub dimension: usize,
    pub batch_size: usize,
    pub threads: usize,
}

impl Default for EmbeddingConfig {
    fn default() -> Self {
        Self {
            provider: "fastembed".into(),
            model: "sentence-transformers/all-MiniLM-L6-v2".into(),
            variant: "AllMiniLML6V2".into(),
            dimension: 384,
            batch_size: 128,
            threads: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EnrichmentConfig {
    pub mode: String,
    pub max_tags: usize,
    pub candidate_limit: usize,
    pub mmr_lambda: f32,
    pub llm_policy: String,
    pub llm_provider: String,
    pub llm_model: String,
    pub llm_endpoint: String,
    pub llm_timeout_secs: u64,
    pub llm_max_content_chars: usize,
    pub llm_keep_alive: String,
}

impl Default for EnrichmentConfig {
    fn default() -> Self {
        Self {
            mode: "embedding".into(),
            max_tags: 12,
            candidate_limit: 32,
            mmr_lambda: 0.75,
            llm_policy: "never".into(),
            llm_provider: "ollama".into(),
            llm_model: "qwen3.5:0.8b".into(),
            llm_endpoint: "http://127.0.0.1:11434".into(),
            llm_timeout_secs: 60,
            llm_max_content_chars: 4_000,
            llm_keep_alive: "5m".into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SearchConfig {
    pub body_enabled: bool,
    pub grep_body: bool,
    pub fulltext: FulltextLanes,
    pub vector: VectorLanes,
    pub rrf_k: f64,
    pub name_weight: f64,
    pub directory_weight: f64,
    pub metadata_weight: f64,
    pub grep_weight: f64,
    pub fulltext_weight: f64,
    pub identity_semantic_weight: f64,
    pub content_semantic_weight: f64,
    pub semantic_candidates: usize,
    pub grep_context: usize,
}

impl Default for SearchConfig {
    fn default() -> Self {
        Self {
            body_enabled: false,
            grep_body: false,
            fulltext: FulltextLanes::default(),
            vector: VectorLanes::default(),
            rrf_k: 60.0,
            name_weight: 8.0,
            directory_weight: 5.0,
            metadata_weight: 3.0,
            grep_weight: 3.0,
            fulltext_weight: 2.5,
            identity_semantic_weight: 2.5,
            content_semantic_weight: 2.0,
            semantic_candidates: 40,
            grep_context: 1,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ServicesConfig {
    pub http_enabled: bool,
    pub mcp_enabled: bool,
    pub bind: String,
    pub port: u16,
    pub token: String,
    pub auto_port: bool,
    pub session_idle_ttl_secs: u64,
    pub max_sessions: usize,
}

impl Default for ServicesConfig {
    fn default() -> Self {
        Self {
            http_enabled: false,
            mcp_enabled: false,
            bind: "127.0.0.1".into(),
            port: 10604,
            token: String::new(),
            auto_port: true,
            session_idle_ttl_secs: 1_800,
            max_sessions: 256,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_config_gets_bounded_cache_and_session_defaults() -> Result<()> {
        let config: Config = toml::from_str("version = 1\n[storage]\nengine = 'surrealkv'\n")?;
        config.validate()?;
        assert_eq!(config.storage.block_cache_mb, 1024);
        assert_eq!(config.services.session_idle_ttl_secs, 1800);
        assert_eq!(config.services.max_sessions, 256);
        Ok(())
    }

    #[test]
    fn invalid_memory_and_session_limits_are_rejected() {
        let mut config = Config::default();
        config.storage.block_cache_mb = 0;
        assert!(config.validate().is_err());
        config.storage.block_cache_mb = usize::MAX;
        assert!(config.validate().is_err());
        config.storage.block_cache_mb = 1024;
        config.services.session_idle_ttl_secs = 0;
        assert!(config.validate().is_err());
        config.services.session_idle_ttl_secs = 1800;
        config.services.max_sessions = 0;
        assert!(config.validate().is_err());
    }

    #[test]
    fn default_config_is_valid() {
        let config = Config::default();
        config.validate().unwrap();
        assert!(!config.index.body.enabled);
        assert!(config.index.fulltext.name);
        assert!(!config.index.fulltext.body);
        assert!(!config.index.vector.identity);
        assert_eq!(config.index.writer.batch_records, 1_000);
        assert_eq!(config.index.writer.batch_bytes_mb, 16);
        assert_eq!(config.index.writer.flush_interval_ms, 500);
        assert!(!config.extraction.ocr);
        assert_eq!(config.extraction.ocr_languages, ["chi_sim", "eng"]);
        assert!(!config.search.body_enabled);
        assert_eq!(config.storage.engine, StorageEngine::RocksDb);
        assert_eq!(config.storage.data_dir, PathBuf::from(".bunbup/data"));
        assert_eq!(config.storage.write_batch_size, 1_000);
        assert!(config.sources.exclude.contains(&".bunbup".to_string()));
    }

    #[test]
    fn project_defaults_to_raw_when_present_and_root_otherwise() {
        let project = tempfile::tempdir().unwrap();
        let context = ProjectContext::new(project.path().to_path_buf(), None).unwrap();
        assert_eq!(context.default_config().sources.roots, [PathBuf::from(".")]);

        fs::create_dir(project.path().join("raw")).unwrap();
        let context = ProjectContext::new(project.path().to_path_buf(), None).unwrap();
        assert_eq!(
            context.default_config().sources.roots,
            [PathBuf::from("raw")]
        );
    }

    #[test]
    fn explicit_legacy_data_directory_is_preserved() {
        let config: Config = toml::from_str(
            r#"
[storage]
data_dir = ".data"
"#,
        )
        .unwrap();

        assert_eq!(config.storage.data_dir, PathBuf::from(".data"));
    }

    #[test]
    fn index_requires_at_least_one_extraction_worker() {
        let mut config = Config::default();
        config.index.extraction_workers = 0;
        assert!(
            config
                .validate()
                .unwrap_err()
                .to_string()
                .contains("index.extraction_workers")
        );
    }

    #[test]
    fn storage_requires_a_nonzero_write_batch() {
        let mut config = Config::default();
        config.storage.write_batch_size = 0;
        assert!(
            config
                .validate()
                .unwrap_err()
                .to_string()
                .contains("storage.write_batch_size")
        );
    }

    #[test]
    fn partial_index_config_receives_concurrency_defaults() {
        let config: Config = toml::from_str(
            r#"
                [index]
                [index.fulltext]
                name = true
            "#,
        )
        .unwrap();
        assert!(!config.index.body.enabled);
        assert!(config.index.extraction_workers > 0);
        assert_eq!(config.index.queue_capacity, 2);
        assert_eq!(config.index.writer, IndexWriterConfig::default());
    }

    #[test]
    fn writer_thresholds_must_be_positive() {
        let mut config = Config::default();
        config.index.writer.batch_records = 0;
        assert!(
            config
                .validate()
                .unwrap_err()
                .to_string()
                .contains("batch_records")
        );

        config.index.writer.batch_records = 1;
        config.index.writer.batch_bytes_mb = 0;
        assert!(
            config
                .validate()
                .unwrap_err()
                .to_string()
                .contains("batch_bytes_mb")
        );

        config.index.writer.batch_bytes_mb = 1;
        config.index.writer.flush_interval_ms = 0;
        assert!(
            config
                .validate()
                .unwrap_err()
                .to_string()
                .contains("flush_interval_ms")
        );
    }

    #[test]
    fn body_dependent_features_require_body_indexing() {
        let mut config = Config::default();
        config.index.fulltext.body = true;
        assert!(
            config
                .validate()
                .unwrap_err()
                .to_string()
                .contains("index.body")
        );

        config.index.fulltext.body = false;
        config.search.body_enabled = true;
        assert!(
            config
                .validate()
                .unwrap_err()
                .to_string()
                .contains("index.body")
        );
    }
}
