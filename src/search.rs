use std::collections::{BTreeSet, HashMap};
use std::fs;

use anyhow::{Context, Result, bail};
use regex::RegexBuilder;
use serde::Deserialize;
use surrealdb::types::SurrealValue;

use crate::cli::SearchMode;
use crate::config::{Config, ProjectContext};
use crate::database::Database;
use crate::embedding::{EmbeddingProvider, FastEmbedProvider};
use crate::model::{FileSummary, GrepResult, SearchResult};
use crate::text::tokenize_for_fts;

#[derive(Debug, Deserialize, SurrealValue)]
struct FileLaneRow {
    file_id: String,
    #[serde(default)]
    score: f64,
}

#[derive(Debug, Deserialize, SurrealValue)]
struct ChunkLaneRow {
    file_id: String,
    text: String,
    line_start: usize,
    line_end: usize,
    #[serde(default)]
    score: f64,
}

#[derive(Debug, Deserialize, SurrealValue)]
struct SemanticRow {
    file_id: String,
    text: String,
    #[serde(default)]
    line_start: Option<usize>,
    #[serde(default)]
    line_end: Option<usize>,
    distance: f64,
}

#[derive(Default)]
struct Accumulator {
    score: f64,
    channels: BTreeSet<String>,
    explanation: Vec<String>,
    snippet: Option<String>,
    line_start: Option<usize>,
    line_end: Option<usize>,
}

pub async fn search(
    context: &ProjectContext,
    config: &Config,
    query: &str,
    mode: SearchMode,
    body_enabled: bool,
    limit: usize,
    explain: bool,
) -> Result<Vec<SearchResult>> {
    search_with_database(
        context,
        config,
        query,
        mode,
        body_enabled,
        limit,
        explain,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn search_with_database(
    context: &ProjectContext,
    config: &Config,
    query: &str,
    mode: SearchMode,
    body_enabled: bool,
    limit: usize,
    explain: bool,
    database: Option<&Database>,
) -> Result<Vec<SearchResult>> {
    let body_requested = mode == SearchMode::Grep || body_enabled;
    if body_requested && !config.index.body.enabled {
        bail!("body retrieval is unavailable; enable index.body and run `bunbup index`");
    }
    let identity_fulltext = config.search.fulltext.name
        || config.search.fulltext.directory
        || config.search.fulltext.metadata;
    let body_fulltext = body_requested && config.search.fulltext.body;
    if mode == SearchMode::Fulltext && !identity_fulltext && !body_fulltext {
        bail!("no full-text search lane is enabled");
    }
    let identity_vector = config.search.vector.identity;
    let body_vector = body_requested && config.search.vector.body;
    if mode == SearchMode::Semantic && !identity_vector && !body_vector {
        bail!("no vector search lane is enabled");
    }
    if mode == SearchMode::Grep && !config.search.grep_body {
        bail!("body grep retrieval is disabled; enable search.grep.body");
    }
    let data_dir = context.data_dir(config);
    let database = match database {
        Some(database) => database.clone(),
        None => {
            Database::open_active_with_cache(
                &data_dir,
                config.storage.lock_timeout_secs,
                config.storage.block_cache_mb,
            )
            .await?
        }
    };
    let candidate_limit = limit.max(config.search.semantic_candidates);
    let mut accumulated = HashMap::<String, Accumulator>::new();
    let fts_query = {
        let value = tokenize_for_fts(query);
        if value.trim().is_empty() {
            query.to_string()
        } else {
            value
        }
    };

    if matches!(mode, SearchMode::Hybrid | SearchMode::Meta) {
        let exact = exact_identity(&database, query, candidate_limit).await?;
        add_file_lane(&mut accumulated, exact, "name-exact", 1000.0, 0.0);
    }

    if matches!(
        mode,
        SearchMode::Hybrid | SearchMode::Meta | SearchMode::Fulltext
    ) {
        if config.search.fulltext.name {
            let name = file_fts(&database, "name_fts", &fts_query, candidate_limit).await?;
            add_file_lane(
                &mut accumulated,
                name,
                "name",
                config.search.name_weight,
                config.search.rrf_k,
            );
        }
        if config.search.fulltext.directory {
            let directory = file_fts(&database, "dir_fts", &fts_query, candidate_limit).await?;
            add_file_lane(
                &mut accumulated,
                directory,
                "directory",
                config.search.directory_weight,
                config.search.rrf_k,
            );
        }
        if config.search.fulltext.metadata {
            let metadata = file_fts(&database, "metadata_fts", &fts_query, candidate_limit).await?;
            add_file_lane(
                &mut accumulated,
                metadata,
                "metadata",
                config.search.metadata_weight,
                config.search.rrf_k,
            );
        }
    }

    if matches!(mode, SearchMode::Hybrid | SearchMode::Fulltext)
        && body_requested
        && config.search.fulltext.body
    {
        let rows = chunk_fts(&database, &fts_query, candidate_limit).await?;
        add_chunk_lane(
            &mut accumulated,
            rows,
            "fulltext",
            config.search.fulltext_weight,
            config.search.rrf_k,
        );
    }

    if matches!(mode, SearchMode::Hybrid | SearchMode::Grep)
        && body_requested
        && config.search.grep_body
    {
        let files = database.list_files().await?;
        let rows = grep_files(
            &files,
            query,
            true,
            true,
            config.search.grep_context,
            candidate_limit,
        )?;
        for (rank, row) in rows.into_iter().enumerate() {
            let contribution =
                config.search.grep_weight / (config.search.rrf_k + rank as f64 + 1.0);
            let entry = accumulated.entry(row.file_id).or_default();
            entry.score += contribution;
            entry.channels.insert("grep".into());
            entry
                .explanation
                .push(format!("grep rank={} +{contribution:.5}", rank + 1));
            set_snippet(entry, row.snippet, Some(row.line), Some(row.line_end));
        }
    }

    if matches!(mode, SearchMode::Hybrid | SearchMode::Semantic) && (identity_vector || body_vector)
    {
        let status = database.status().await?;
        if (identity_vector && status.identity_embeddings > 0)
            || (body_vector && status.content_embeddings > 0)
        {
            let mut embedder = FastEmbedProvider::load(
                &config.embedding,
                &data_dir.join("models/fastembed"),
                false,
            )?;
            let vector = embedder.embed(vec![query.to_string()])?.remove(0);
            if identity_vector {
                let identity =
                    semantic_lane(&database, "identity_embedding", &vector, candidate_limit)
                        .await?;
                add_semantic_lane(
                    &mut accumulated,
                    identity,
                    "identity-semantic",
                    config.search.identity_semantic_weight,
                    config.search.rrf_k,
                );
            }
            if body_vector {
                let content =
                    semantic_lane(&database, "chunk_embedding", &vector, candidate_limit).await?;
                add_semantic_lane(
                    &mut accumulated,
                    content,
                    "content-semantic",
                    config.search.content_semantic_weight,
                    config.search.rrf_k,
                );
            }
        }
    }

    let mut results = Vec::new();
    for (file_id, entry) in accumulated {
        let Some(file) = database.get_file(&file_id).await? else {
            continue;
        };
        results.push(SearchResult {
            file_id,
            path: file.path,
            name: file.name,
            tags: file.tags,
            score: entry.score,
            channels: entry.channels.into_iter().collect(),
            snippet: entry.snippet,
            line_start: entry.line_start,
            line_end: entry.line_end,
            explanation: explain.then_some(entry.explanation),
        });
    }
    results.sort_by(|left, right| right.score.total_cmp(&left.score));
    results.truncate(limit);
    Ok(results)
}

pub fn grep_files(
    files: &[FileSummary],
    pattern: &str,
    fixed: bool,
    ignore_case: bool,
    context_lines: usize,
    limit: usize,
) -> Result<Vec<GrepResult>> {
    let expression = if fixed {
        regex::escape(pattern)
    } else {
        pattern.to_string()
    };
    let regex = RegexBuilder::new(&expression)
        .case_insensitive(ignore_case)
        .build()
        .with_context(|| format!("invalid regular expression: {pattern}"))?;
    let mut output = Vec::new();
    for file in files {
        let Ok(content) = fs::read_to_string(&file.cache_path) else {
            continue;
        };
        let lines: Vec<&str> = content.lines().collect();
        for (index, line) in lines.iter().enumerate() {
            if !regex.is_match(line) {
                continue;
            }
            let start = index.saturating_sub(context_lines);
            let end = (index + context_lines + 1).min(lines.len());
            output.push(GrepResult {
                file_id: file.file_id.clone(),
                path: file.path.clone(),
                line: index + 1,
                line_end: end,
                snippet: lines[start..end].join("\n"),
            });
            if output.len() >= limit {
                return Ok(output);
            }
        }
    }
    Ok(output)
}

async fn exact_identity(
    database: &Database,
    query: &str,
    limit: usize,
) -> Result<Vec<FileLaneRow>> {
    let mut response = database
        .client
        .query(
            "SELECT file_id, 1.0 AS score FROM file \
             WHERE string::lowercase(name) = $query \
                OR string::lowercase(stem) = $query \
                OR string::lowercase(name) CONTAINS $query \
             LIMIT $limit",
        )
        .bind(("query", query.to_lowercase()))
        .bind(("limit", limit))
        .await?;
    Ok(response.take(0)?)
}

async fn file_fts(
    database: &Database,
    field: &str,
    query: &str,
    limit: usize,
) -> Result<Vec<FileLaneRow>> {
    let query_text = format!(
        "SELECT file_id, search::score(0) AS score FROM file \
         WHERE {field} @0@ $query ORDER BY score DESC LIMIT $limit"
    );
    let mut response = database
        .client
        .query(query_text)
        .bind(("query", query.to_string()))
        .bind(("limit", limit))
        .await?;
    Ok(response.take(0)?)
}

async fn chunk_fts(database: &Database, query: &str, limit: usize) -> Result<Vec<ChunkLaneRow>> {
    let mut response = database
        .client
        .query(
            "SELECT file_id, text, line_start, line_end, search::score(0) AS score FROM chunk \
             WHERE fts_text @0@ $query ORDER BY score DESC LIMIT $limit",
        )
        .bind(("query", query.to_string()))
        .bind(("limit", limit))
        .await?;
    Ok(response.take(0)?)
}

async fn semantic_lane(
    database: &Database,
    table: &str,
    vector: &[f32],
    limit: usize,
) -> Result<Vec<SemanticRow>> {
    let query = format!(
        "SELECT file_id, text, line_start, line_end, vector::distance::knn() AS distance \
         FROM {table} WHERE vector <|{limit},100|> $vector ORDER BY distance"
    );
    let mut response = database
        .client
        .query(query)
        .bind(("vector", vector.to_vec()))
        .await?;
    Ok(response.take(0)?)
}

fn add_file_lane(
    accumulated: &mut HashMap<String, Accumulator>,
    rows: Vec<FileLaneRow>,
    channel: &str,
    weight: f64,
    rrf_k: f64,
) {
    for (rank, row) in rows.into_iter().enumerate() {
        let contribution = if rrf_k == 0.0 {
            weight
        } else {
            weight / (rrf_k + rank as f64 + 1.0)
        };
        let entry = accumulated.entry(row.file_id).or_default();
        entry.score += contribution;
        entry.channels.insert(channel.into());
        entry.explanation.push(format!(
            "{channel} rank={} bm25={:.4} +{contribution:.5}",
            rank + 1,
            row.score
        ));
    }
}

fn add_chunk_lane(
    accumulated: &mut HashMap<String, Accumulator>,
    rows: Vec<ChunkLaneRow>,
    channel: &str,
    weight: f64,
    rrf_k: f64,
) {
    for (rank, row) in rows.into_iter().enumerate() {
        let contribution = weight / (rrf_k + rank as f64 + 1.0);
        let entry = accumulated.entry(row.file_id).or_default();
        entry.score += contribution;
        entry.channels.insert(channel.into());
        entry.explanation.push(format!(
            "{channel} rank={} bm25={:.4} +{contribution:.5}",
            rank + 1,
            row.score
        ));
        set_snippet(entry, row.text, Some(row.line_start), Some(row.line_end));
    }
}

fn add_semantic_lane(
    accumulated: &mut HashMap<String, Accumulator>,
    rows: Vec<SemanticRow>,
    channel: &str,
    weight: f64,
    rrf_k: f64,
) {
    for (rank, row) in rows.into_iter().enumerate() {
        let contribution = weight / (rrf_k + rank as f64 + 1.0);
        let entry = accumulated.entry(row.file_id).or_default();
        entry.score += contribution;
        entry.channels.insert(channel.into());
        entry.explanation.push(format!(
            "{channel} rank={} distance={:.4} +{contribution:.5}",
            rank + 1,
            row.distance
        ));
        set_snippet(entry, row.text, row.line_start, row.line_end);
    }
}

fn set_snippet(
    entry: &mut Accumulator,
    snippet: String,
    line_start: Option<usize>,
    line_end: Option<usize>,
) {
    if entry.snippet.is_none() && !snippet.trim().is_empty() {
        entry.snippet = Some(snippet);
        entry.line_start = line_start;
        entry.line_end = line_end;
    }
}
