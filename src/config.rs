use std::fs;
use std::path::{Path, PathBuf};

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
        self.apply_runtime_overrides(&mut config);
        config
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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WatchConfig {
    pub interval_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct IndexConfig {
    pub fulltext: bool,
    pub vector: bool,
    pub extraction_workers: usize,
    pub queue_capacity: usize,
}

impl Default for IndexConfig {
    fn default() -> Self {
        Self {
            fulltext: true,
            vector: true,
            extraction_workers: default_extraction_workers(),
            queue_capacity: 2,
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
    pub generation_retention: usize,
    pub lock_timeout_secs: u64,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            data_dir: PathBuf::from(".data"),
            generation_retention: 2,
            lock_timeout_secs: 30,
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
            roots: vec![PathBuf::from("raw"), PathBuf::from("data/raw")],
            include_hidden: false,
            follow_symlinks: false,
            max_file_size_mb: 128,
            exclude: vec![
                ".data".into(),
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
            ocr: true,
            ocr_languages: vec!["eng".into()],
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
    pub fulltext_enabled: bool,
    pub semantic_enabled: bool,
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
            fulltext_enabled: true,
            semantic_enabled: true,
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
}

impl Default for ServicesConfig {
    fn default() -> Self {
        Self {
            http_enabled: false,
            mcp_enabled: false,
            bind: "127.0.0.1".into(),
            port: 19829,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_is_valid() {
        Config::default().validate().unwrap();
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
    fn legacy_index_config_receives_concurrency_defaults() {
        let config: Config = toml::from_str(
            r#"
                [index]
                fulltext = true
                vector = false
            "#,
        )
        .unwrap();
        assert!(config.index.extraction_workers > 0);
        assert_eq!(config.index.queue_capacity, 2);
    }
}
