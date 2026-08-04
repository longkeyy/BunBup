use std::collections::HashSet;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::EnrichmentConfig;

const SYSTEM_PROMPT: &str = "You are a local file-indexing tag extractor. Return concise, specific tags and keywords that improve retrieval. Preserve important technical names. Avoid generic words such as file, document, content, data, path, and folder.";

#[derive(Serialize)]
struct GenerateRequest<'a> {
    model: &'a str,
    system: &'a str,
    prompt: String,
    stream: bool,
    think: bool,
    format: Value,
    options: Value,
    keep_alive: &'a str,
}

#[derive(Deserialize)]
struct GenerateResponse {
    response: String,
}

#[derive(Deserialize)]
struct TagResponse {
    tags: Vec<String>,
}

pub struct TagInput<'a> {
    pub name: &'a str,
    pub relative_path: &'a str,
    pub metadata: &'a str,
    pub content: &'a str,
    pub existing_tags: &'a [String],
}

pub async fn extract_tags(config: &EnrichmentConfig, input: TagInput<'_>) -> Result<Vec<String>> {
    let client = client(config)?;
    let prompt = format!(
        "Extract up to {} retrieval tags from the file below. Use the source language where practical. Return JSON matching the schema exactly.\n\nFilename: {}\nRelative path: {}\nMetadata: {}\nExisting tags: {}\nContent:\n{}",
        config.max_tags,
        input.name,
        input.relative_path,
        truncate(input.metadata, 1_500),
        input.existing_tags.join(", "),
        truncate(input.content, config.llm_max_content_chars),
    );
    let request = GenerateRequest {
        model: &config.llm_model,
        system: SYSTEM_PROMPT,
        prompt,
        stream: false,
        think: false,
        format: tag_schema(config.max_tags),
        options: json!({"temperature": 0, "num_predict": 128}),
        keep_alive: &config.llm_keep_alive,
    };
    let response = client
        .post(api_url(config, "generate"))
        .json(&request)
        .send()
        .await
        .context("cannot reach the Ollama generate API")?
        .error_for_status()
        .context("Ollama rejected the tag extraction request")?
        .json::<GenerateResponse>()
        .await
        .context("invalid Ollama generate response")?;
    let parsed: TagResponse = serde_json::from_str(&response.response)
        .context("Ollama returned invalid structured tag JSON")?;
    Ok(sanitize_tags(parsed.tags, config.max_tags))
}

pub async fn pull_model(config: &EnrichmentConfig) -> Result<()> {
    let response = client(config)?
        .post(api_url(config, "pull"))
        .json(&json!({"model": config.llm_model, "stream": false}))
        .send()
        .await
        .context("cannot reach the Ollama pull API")?
        .error_for_status()
        .context("Ollama could not pull the configured model")?;
    let body: Value = response
        .json()
        .await
        .context("invalid Ollama pull response")?;
    if body.get("status").and_then(Value::as_str) != Some("success") {
        bail!("Ollama pull did not report success: {body}");
    }
    Ok(())
}

pub fn should_enrich(config: &EnrichmentConfig, tag_count: usize) -> bool {
    match config.llm_policy.as_str() {
        "always" => true,
        "fallback" => tag_count < config.max_tags,
        _ => false,
    }
}

pub fn merge_tags(local: Vec<String>, generated: Vec<String>, max_tags: usize) -> Vec<String> {
    let local_keep = local.len().min(max_tags.div_ceil(2));
    let mut candidates = Vec::with_capacity(local.len() + generated.len());
    candidates.extend(local[..local_keep].iter().cloned());
    candidates.extend(generated);
    candidates.extend(local[local_keep..].iter().cloned());
    sanitize_tags(candidates, max_tags)
}

fn client(config: &EnrichmentConfig) -> Result<Client> {
    Ok(Client::builder()
        .timeout(Duration::from_secs(config.llm_timeout_secs))
        .build()?)
}

fn api_url(config: &EnrichmentConfig, operation: &str) -> String {
    format!(
        "{}/api/{operation}",
        config.llm_endpoint.trim_end_matches('/')
    )
}

fn tag_schema(max_tags: usize) -> Value {
    json!({
        "type": "object",
        "properties": {
            "tags": {
                "type": "array",
                "items": {"type": "string"},
                "maxItems": max_tags
            }
        },
        "required": ["tags"],
        "additionalProperties": false
    })
}

fn sanitize_tags(tags: Vec<String>, max_tags: usize) -> Vec<String> {
    let mut seen = HashSet::new();
    tags.into_iter()
        .map(|tag| {
            tag.trim()
                .trim_matches(|ch: char| !ch.is_alphanumeric() && ch != '-' && ch != '_')
                .to_string()
        })
        .filter(|tag| (2..=40).contains(&tag.chars().count()))
        .filter(|tag| seen.insert(tag.to_lowercase()))
        .take(max_tags)
        .collect()
}

fn truncate(value: &str, max_chars: usize) -> String {
    value.chars().take(max_chars).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_local_and_generated_tags_with_stable_priority() {
        let local = vec!["filename".into(), "directory".into(), "generic".into()];
        let generated = vec!["SurrealDB".into(), "filename".into(), "HNSW".into()];
        assert_eq!(
            merge_tags(local, generated, 4),
            vec!["filename", "directory", "SurrealDB", "HNSW"]
        );
    }
}
