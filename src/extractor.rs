use std::path::Path;

use anyhow::{Context, Result};
use serde_json::Value;
use xberg::{ExtractInput, ExtractionConfig, OcrConfig, extract};

use crate::config::ExtractionSettings;

#[derive(Debug)]
pub struct ExtractedFile {
    pub content: String,
    pub mime_type: String,
    pub metadata: Value,
    pub metadata_text: String,
    pub status: String,
}

pub async fn extract_file(path: &Path, settings: &ExtractionSettings) -> Result<ExtractedFile> {
    let config = ExtractionConfig {
        use_cache: false,
        ocr: settings.ocr.then(|| OcrConfig {
            language: settings.ocr_languages.clone(),
            ..Default::default()
        }),
        disable_ocr: !settings.ocr,
        extraction_timeout_secs: Some(settings.timeout_secs),
        ..Default::default()
    };
    let input = ExtractInput::from_uri(path.to_string_lossy().into_owned());
    match extract(input, &config).await {
        Ok(output) if !output.results.is_empty() => {
            let document = output
                .results
                .into_iter()
                .next()
                .expect("checked non-empty");
            let metadata = serde_json::to_value(&document.metadata)?;
            Ok(ExtractedFile {
                content: document.content,
                mime_type: document.mime_type.into_owned(),
                metadata_text: flatten_metadata(&metadata),
                metadata,
                status: "ok".into(),
            })
        }
        Ok(output) => fallback(
            path,
            format!("xberg returned {} errors", output.errors.len()),
        ),
        Err(error) => fallback(path, error.to_string()),
    }
}

fn fallback(path: &Path, reason: String) -> Result<ExtractedFile> {
    let bytes = std::fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
    let content = String::from_utf8(bytes).unwrap_or_default();
    let mime_type = mime_guess::from_path(path)
        .first_or_octet_stream()
        .essence_str()
        .to_string();
    Ok(ExtractedFile {
        content,
        mime_type,
        metadata: serde_json::json!({"extraction_error": reason}),
        metadata_text: reason,
        status: "fallback".into(),
    })
}

pub fn flatten_metadata(value: &Value) -> String {
    fn visit(value: &Value, output: &mut Vec<String>) {
        match value {
            Value::Null => {}
            Value::Bool(value) => output.push(value.to_string()),
            Value::Number(value) => output.push(value.to_string()),
            Value::String(value) if !value.trim().is_empty() => output.push(value.clone()),
            Value::String(_) => {}
            Value::Array(values) => values.iter().for_each(|value| visit(value, output)),
            Value::Object(values) => values.values().for_each(|value| visit(value, output)),
        }
    }

    let mut output = Vec::new();
    visit(value, &mut output);
    output.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_is_flattened_for_search() {
        let value = serde_json::json!({"title": "Design", "authors": ["Ada", "Lin"]});
        let text = flatten_metadata(&value);
        assert!(text.contains("Design"));
        assert!(text.contains("Ada"));
    }
}
