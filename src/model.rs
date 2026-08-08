use serde::{Deserialize, Serialize};
use surrealdb::types::SurrealValue;

#[derive(Debug, Clone, Default, Serialize, Deserialize, SurrealValue, PartialEq, Eq)]
#[serde(default)]
pub struct CapabilityState {
    pub metadata: String,
    pub name_fts: String,
    pub directory_fts: String,
    pub metadata_fts: String,
    pub body: String,
    pub body_fts: String,
    pub identity_vector: String,
    pub body_vector: String,
    pub enrichment: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, SurrealValue)]
pub struct FileRecord {
    pub file_id: String,
    pub root: String,
    pub path: String,
    pub relative_path: String,
    pub name: String,
    pub name_fts: String,
    pub stem: String,
    pub extension: String,
    pub dir_path: String,
    pub dir_fts: String,
    pub mime_type: String,
    pub size: u64,
    pub modified_ns: u64,
    pub content_hash: String,
    pub pipeline_signature: String,
    pub cache_path: String,
    pub metadata: serde_json::Value,
    pub metadata_text: String,
    pub metadata_fts: String,
    pub identity_text: String,
    pub tags: Vec<String>,
    pub chunk_count: usize,
    pub indexed_at_ms: u64,
    pub last_seen_at_ms: u64,
    pub extraction_status: String,
    pub embedding_status: String,
    pub enrichment_status: String,
    pub capabilities: CapabilityState,
}

#[derive(Debug, Clone, Serialize, Deserialize, SurrealValue)]
pub struct ChunkRecord {
    pub chunk_id: String,
    pub file_id: String,
    pub ordinal: usize,
    pub text: String,
    pub fts_text: String,
    pub line_start: usize,
    pub line_end: usize,
    pub content_hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, SurrealValue)]
pub struct EmbeddingRecord {
    pub embedding_id: String,
    pub file_id: String,
    pub chunk_id: Option<String>,
    pub text: String,
    pub line_start: Option<usize>,
    pub line_end: Option<usize>,
    pub model: String,
    pub vector: Vec<f32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, SurrealValue)]
pub struct FileSummary {
    pub file_id: String,
    pub path: String,
    pub name: String,
    pub tags: Vec<String>,
    #[serde(default)]
    pub mime_type: String,
    #[serde(default)]
    pub metadata: serde_json::Value,
    #[serde(default)]
    pub metadata_text: String,
    #[serde(default)]
    pub extraction_status: String,
    pub cache_path: String,
    pub content_hash: String,
    pub pipeline_signature: String,
    pub size: u64,
    pub modified_ns: u64,
    #[serde(default)]
    pub capabilities: CapabilityState,
    #[serde(default)]
    pub last_seen_at_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize, SurrealValue)]
pub struct FileScanState {
    pub file_id: String,
    pub path: String,
    pub size: u64,
    pub modified_ns: u64,
    #[serde(default)]
    pub capabilities: CapabilityState,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResult {
    pub file_id: String,
    pub path: String,
    pub name: String,
    pub tags: Vec<String>,
    pub score: f64,
    pub channels: Vec<String>,
    pub snippet: Option<String>,
    pub line_start: Option<usize>,
    pub line_end: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub explanation: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GrepResult {
    pub file_id: String,
    pub path: String,
    pub line: usize,
    pub line_end: usize,
    pub snippet: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusReport {
    pub generation: String,
    pub storage_engine: String,
    pub files: usize,
    pub chunks: usize,
    pub identity_embeddings: usize,
    pub content_embeddings: usize,
}
