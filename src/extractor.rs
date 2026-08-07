use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;
use tokio::task;
use xberg::{ExtractInput, ExtractionConfig, OcrConfig, extract};

use crate::config::{BodyEngine, BodyIndexConfig, ExtractionSettings};

#[derive(Debug)]
pub struct ExtractedFile {
    pub content: String,
    pub mime_type: String,
    pub metadata: Value,
    pub metadata_text: String,
    pub status: String,
    pub cache_extension: String,
}

pub fn lightweight_metadata(path: &Path, size: u64, modified_ns: u64) -> ExtractedFile {
    let extension = path
        .extension()
        .map(|value| value.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let mime_type = mime_guess::from_path(path)
        .first_or_octet_stream()
        .essence_str()
        .to_string();
    let metadata = serde_json::json!({
        "source": "filesystem",
        "extension": extension,
        "mime_type": mime_type,
        "size_bytes": size,
        "modified_ns": modified_ns,
    });
    ExtractedFile {
        content: String::new(),
        mime_type,
        metadata_text: flatten_metadata(&metadata),
        metadata,
        status: "metadata-only".into(),
        cache_extension: String::new(),
    }
}

pub async fn extract_file(
    path: &Path,
    settings: &ExtractionSettings,
    body: &BodyIndexConfig,
    size: u64,
    modified_ns: u64,
) -> Result<ExtractedFile> {
    let primary = extract_with_engine(path, settings, body.engine, size, modified_ns).await;
    match primary {
        Ok(extracted) => Ok(extracted),
        Err(primary_error) if body.fallback => {
            let fallback_engine = match body.engine {
                BodyEngine::Xberg => BodyEngine::Anydoc,
                BodyEngine::Anydoc => BodyEngine::Xberg,
            };
            let mut extracted = extract_with_engine(
                path,
                settings,
                fallback_engine,
                size,
                modified_ns,
            )
            .await
            .with_context(|| {
                format!(
                    "body extraction failed with {:?} ({primary_error:#}) and fallback {:?}",
                    body.engine, fallback_engine
                )
            })?;
            extracted.status = format!("{}:fallback", extracted.status);
            Ok(extracted)
        }
        Err(error) => Err(error),
    }
}

async fn extract_with_engine(
    path: &Path,
    settings: &ExtractionSettings,
    engine: BodyEngine,
    size: u64,
    modified_ns: u64,
) -> Result<ExtractedFile> {
    match engine {
        BodyEngine::Xberg => extract_with_xberg(path, settings).await,
        BodyEngine::Anydoc => extract_with_anydoc(path, size, modified_ns).await,
    }
}

async fn extract_with_anydoc(path: &Path, size: u64, modified_ns: u64) -> Result<ExtractedFile> {
    if !anydoc_supports(path) {
        bail!("AnyDoc does not support {}", path.display());
    }
    let owned_path = path.to_path_buf();
    let conversion = match task::spawn_blocking(move || anydoc::to_markdown(owned_path)).await {
        Ok(result) => result.map_err(|error| anyhow!(error.to_string())),
        Err(error) => Err(anyhow!(error).context("AnyDoc worker terminated")),
    };
    match conversion {
        Ok(markdown) if !markdown.trim().is_empty() => {
            let mut extracted = lightweight_metadata(path, size, modified_ns);
            extracted.content = markdown;
            extracted.cache_extension = "md".into();
            extracted.status = "ok:anydoc".into();
            Ok(extracted)
        }
        Ok(_) => bail!(
            "AnyDoc returned an empty Markdown document for {}",
            path.display()
        ),
        Err(error) => Err(error)
            .with_context(|| format!("AnyDoc could not convert {} to Markdown", path.display())),
    }
}

async fn extract_with_xberg(path: &Path, settings: &ExtractionSettings) -> Result<ExtractedFile> {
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
                cache_extension: "txt".into(),
            })
        }
        Ok(output) => bail!(
            "Xberg returned no document for {} ({} errors)",
            path.display(),
            output.errors.len()
        ),
        Err(error) => {
            Err(error).with_context(|| format!("Xberg could not extract {}", path.display()))
        }
    }
}

pub(crate) fn anydoc_supports(path: &Path) -> bool {
    anydoc::Format::from_path(path).is_some()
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

    #[test]
    fn anydoc_support_is_limited_to_document_formats() {
        assert!(anydoc_supports(Path::new("report.docx")));
        assert!(anydoc_supports(Path::new("slides.pptx")));
        assert!(anydoc_supports(Path::new("table.csv")));
        assert!(!anydoc_supports(Path::new("notes.txt")));
        assert!(!anydoc_supports(Path::new("photo.png")));
    }

    #[test]
    fn lightweight_metadata_does_not_read_a_body() {
        let extracted = lightweight_metadata(Path::new("archive/report.pdf"), 42, 99);

        assert!(extracted.content.is_empty());
        assert!(extracted.cache_extension.is_empty());
        assert_eq!(extracted.mime_type, "application/pdf");
        assert_eq!(extracted.status, "metadata-only");
        assert!(extracted.metadata_text.contains("42"));
    }

    #[tokio::test]
    async fn anydoc_replaces_supported_body_with_markdown() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let path = temporary.path().join("inventory.csv");
        std::fs::write(&path, "item,count\nkeyboard,2\n")?;
        let settings = ExtractionSettings::default();
        let body = BodyIndexConfig {
            enabled: true,
            engine: BodyEngine::Anydoc,
            fallback: true,
        };

        let extracted = extract_file(&path, &settings, &body, 22, 1).await?;

        assert_eq!(extracted.cache_extension, "md");
        assert_eq!(extracted.status, "ok:anydoc");
        assert!(extracted.content.contains("keyboard"));
        assert!(extracted.content.contains('|'));
        Ok(())
    }

    #[tokio::test]
    async fn unsupported_anydoc_format_falls_back_to_xberg() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let path = temporary.path().join("notes.txt");
        std::fs::write(&path, "plain fallback text")?;
        let body = BodyIndexConfig {
            enabled: true,
            engine: BodyEngine::Anydoc,
            fallback: true,
        };

        let extracted = extract_file(&path, &ExtractionSettings::default(), &body, 19, 1).await?;

        assert_eq!(extracted.cache_extension, "txt");
        assert!(extracted.status.contains("fallback"));
        assert!(extracted.content.contains("fallback text"));
        Ok(())
    }

    #[tokio::test]
    async fn anydoc_failure_is_reported_when_fallback_is_disabled() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let path = temporary.path().join("broken.rtf");
        std::fs::write(&path, "this is not an RTF document")?;
        let body = BodyIndexConfig {
            enabled: true,
            engine: BodyEngine::Anydoc,
            fallback: false,
        };

        let error = extract_file(&path, &ExtractionSettings::default(), &body, 27, 1)
            .await
            .unwrap_err();

        assert!(error.to_string().contains("AnyDoc could not convert"));
        Ok(())
    }
}
