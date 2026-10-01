use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use serde::Serialize;

use crate::cli::{ProgressMode, SearchMode};
use crate::config::{BodyEngine, Config, ProjectContext, StorageEngine};
use crate::database::{Database, active_generation, now_ms};
use crate::embedding::{EmbeddingProvider, FastEmbedProvider};
use crate::progress::{CancellationToken, IndexState, ProgressSession};
use crate::{indexer, search as search_engine};

const SCHEMA_TEMPLATE: &str = r#"version: 1
layers:
  raw:
    mutable: false
    description: Original files are read-only inputs.
  derived:
    mutable: true
    description: Extracted text, metadata, tags, chunks, full-text indexes and vectors.
  intent:
    mutable: true
    description: Project schema, purpose and retrieval policy.
entities:
  - file
  - chunk
  - tag
relations:
  - file_contains_chunk
  - file_has_tag
extensions:
  audio: disabled
  video: disabled
  http: reserved
  mcp: reserved
"#;

const PURPOSE_TEMPLATE: &str = r#"# BunBup Purpose

This project is a local, read-only search index over source files.

Default indexing and retrieval use filename, directory and lightweight metadata full-text lanes. Vectors, body extraction and OCR are disabled by default and can be enabled independently; body retrieval remains independently gated at query time. Derived data may be rebuilt at any time; source files must never be modified. Audio and video extraction are intentionally disabled in version 1.
"#;

pub struct InitOptions {
    pub sources: Vec<PathBuf>,
    pub body: bool,
    pub body_engine: BodyEngine,
    pub body_fallback: bool,
    pub ocr: bool,
    pub no_fulltext: bool,
    pub vector: bool,
    pub force: bool,
}

#[derive(Clone, Copy)]
struct ConfigKeySpec {
    key: &'static str,
    aliases: &'static [&'static str],
    values: &'static str,
    description: &'static str,
}

const SETTING_SPECS: &[ConfigKeySpec] = &[
    ConfigKeySpec {
        key: "storage.block_cache_mb",
        aliases: &[],
        values: "integer > 0 (MiB)",
        description: "Per-project database block cache capacity; restart running services to apply.",
    },
    ConfigKeySpec {
        key: "services.session_idle_ttl_secs",
        aliases: &[],
        values: "integer > 0",
        description: "MCP session idle timeout in seconds; restart running services to apply.",
    },
    ConfigKeySpec {
        key: "services.max_sessions",
        aliases: &[],
        values: "integer > 0",
        description: "Maximum MCP sessions per project across HTTP transports; restart running services to apply.",
    },
    ConfigKeySpec {
        key: "services.token",
        aliases: &["mcp.token"],
        values: "string",
        description: "Project MCP token; an empty token allows anonymous access.",
    },
    ConfigKeySpec {
        key: "services.bind",
        aliases: &["mcp.bind"],
        values: "IP address",
        description: "Default MCP HTTP listen address.",
    },
    ConfigKeySpec {
        key: "services.port",
        aliases: &["mcp.port"],
        values: "1..65535",
        description: "Last successful or configured MCP HTTP port.",
    },
    ConfigKeySpec {
        key: "watch.interval_secs",
        aliases: &["watch.interval"],
        values: "integer > 0",
        description: "Seconds between automatic scans.",
    },
    ConfigKeySpec {
        key: "index.body.engine",
        aliases: &["body.engine"],
        values: "xberg | anydoc",
        description: "Primary body extraction engine; applied on the next body index run.",
    },
    ConfigKeySpec {
        key: "index.body.fallback",
        aliases: &["body.fallback"],
        values: "true | false",
        description: "Fall back to the other body engine when primary extraction fails.",
    },
    ConfigKeySpec {
        key: "extraction.ocr_languages",
        aliases: &["ocr.languages", "ocr_languages"],
        values: "comma-separated languages",
        description: "OCR languages, for example chi_sim,eng; OCR is enabled separately.",
    },
    ConfigKeySpec {
        key: "index.extraction_workers",
        aliases: &["index.workers", "extraction_workers"],
        values: "integer > 0",
        description: "Parallel file preparation workers used by index and watch.",
    },
    ConfigKeySpec {
        key: "index.queue_capacity",
        aliases: &["index.queue", "queue_capacity"],
        values: "integer >= 0",
        description: "Prepared-file queue capacity before embedding and database writes.",
    },
    ConfigKeySpec {
        key: "storage.engine",
        aliases: &["database.engine", "db.engine"],
        values: "rocksdb | surrealkv",
        description: "Embedded engine for newly created generations; existing generations keep their recorded engine.",
    },
    ConfigKeySpec {
        key: "storage.write_batch_size",
        aliases: &["storage.batch_size", "database.batch_size", "db.batch_size"],
        values: "integer > 0",
        description: "Maximum unchanged-file timestamps refreshed by one database update.",
    },
    ConfigKeySpec {
        key: "index.writer.batch_records",
        aliases: &["writer.batch_records"],
        values: "integer > 0",
        description: "Maximum file records committed in one database batch.",
    },
    ConfigKeySpec {
        key: "index.writer.batch_bytes_mb",
        aliases: &["writer.batch_bytes_mb"],
        values: "integer > 0",
        description: "Maximum estimated serialized size of one database batch in MiB.",
    },
    ConfigKeySpec {
        key: "index.writer.flush_interval_ms",
        aliases: &["writer.flush_interval_ms"],
        values: "integer > 0",
        description: "Maximum time prepared records wait before a database batch is committed.",
    },
];

const CAPABILITY_SPECS: &[ConfigKeySpec] = &[
    ConfigKeySpec {
        key: "index.fulltext",
        aliases: &[],
        values: "on | off",
        description: "Name, directory and metadata full-text indexes as a group.",
    },
    ConfigKeySpec {
        key: "index.fulltext.name",
        aliases: &[],
        values: "on | off",
        description: "Filename full-text index.",
    },
    ConfigKeySpec {
        key: "index.fulltext.directory",
        aliases: &[],
        values: "on | off",
        description: "Directory full-text index.",
    },
    ConfigKeySpec {
        key: "index.fulltext.metadata",
        aliases: &[],
        values: "on | off",
        description: "File metadata full-text index.",
    },
    ConfigKeySpec {
        key: "index.fulltext.body",
        aliases: &[],
        values: "on | off",
        description: "Extracted body full-text index; enabling it also enables body extraction.",
    },
    ConfigKeySpec {
        key: "index.vector.identity",
        aliases: &["index.vector"],
        values: "on | off",
        description: "Filename, directory and metadata semantic vector index.",
    },
    ConfigKeySpec {
        key: "index.vector.body",
        aliases: &[],
        values: "on | off",
        description: "Extracted body semantic vector index; enabling it also enables body extraction.",
    },
    ConfigKeySpec {
        key: "index.body",
        aliases: &[],
        values: "on | off",
        description: "Body extraction and cache; disabling it also disables every body lane.",
    },
    ConfigKeySpec {
        key: "search.fulltext",
        aliases: &[],
        values: "on | off",
        description: "Name, directory and metadata full-text search lanes as a group.",
    },
    ConfigKeySpec {
        key: "search.fulltext.name",
        aliases: &[],
        values: "on | off",
        description: "Filename full-text search lane.",
    },
    ConfigKeySpec {
        key: "search.fulltext.directory",
        aliases: &[],
        values: "on | off",
        description: "Directory full-text search lane.",
    },
    ConfigKeySpec {
        key: "search.fulltext.metadata",
        aliases: &[],
        values: "on | off",
        description: "File metadata full-text search lane.",
    },
    ConfigKeySpec {
        key: "search.fulltext.body",
        aliases: &[],
        values: "on | off",
        description: "Extracted body full-text search lane.",
    },
    ConfigKeySpec {
        key: "search.vector.identity",
        aliases: &["search.vector"],
        values: "on | off",
        description: "Filename, directory and metadata semantic search lane.",
    },
    ConfigKeySpec {
        key: "search.vector.body",
        aliases: &[],
        values: "on | off",
        description: "Extracted body semantic search lane.",
    },
    ConfigKeySpec {
        key: "search.body",
        aliases: &[],
        values: "on | off",
        description: "Default body retrieval gate for search commands.",
    },
    ConfigKeySpec {
        key: "search.grep.body",
        aliases: &[],
        values: "on | off",
        description: "Extracted body grep lane.",
    },
    ConfigKeySpec {
        key: "ocr",
        aliases: &["extraction.ocr"],
        values: "on | off",
        description: "OCR during body extraction; disabled by default.",
    },
];

#[derive(Serialize)]
struct ConfigCatalog {
    settings: Vec<ConfigCatalogEntry>,
    capabilities: Vec<ConfigCatalogEntry>,
}

#[derive(Serialize)]
struct ConfigCatalogEntry {
    key: &'static str,
    aliases: &'static [&'static str],
    current: serde_json::Value,
    values: &'static str,
    description: &'static str,
}

pub async fn init(context: &ProjectContext, options: InitOptions) -> Result<()> {
    let mut config = if options.force || !context.config_path().exists() {
        context.default_config()
    } else {
        bail!(
            "configuration already exists: {}; pass --force to replace it",
            context.config_path().display()
        );
    };
    if !options.sources.is_empty() {
        config.sources.roots = options.sources;
    }
    config.index.body.enabled = options.body;
    config.index.body.engine = options.body_engine;
    config.index.body.fallback = options.body_fallback;
    config.extraction.ocr = options.ocr;
    config.index.fulltext.name = !options.no_fulltext;
    config.index.fulltext.directory = !options.no_fulltext;
    config.index.fulltext.metadata = !options.no_fulltext;
    config.index.fulltext.body = options.body && !options.no_fulltext;
    config.index.vector.identity = options.vector;
    config.index.vector.body = false;
    config.search.fulltext = config.index.fulltext.clone();
    config.search.vector.identity = options.vector;
    config.search.vector.body = false;
    config.search.grep_body = options.body;
    config.validate()?;
    config.write(&context.config_path(), options.force)?;

    let control_dir = context.root.join(".bunbup");
    fs::create_dir_all(&control_dir)?;
    write_control_file(
        &control_dir.join("schema.yaml"),
        SCHEMA_TEMPLATE,
        options.force,
    )?;
    write_control_file(
        &control_dir.join("purpose.md"),
        PURPOSE_TEMPLATE,
        options.force,
    )?;
    fs::create_dir_all(context.data_dir(&config))?;

    println!("initialized {}", context.root.display());
    println!("config: {}", context.config_path().display());
    for source in &config.sources.roots {
        println!("source: {}", source.display());
    }
    Ok(())
}

pub fn config_show(context: &ProjectContext, json: bool) -> Result<()> {
    let config = context.load_config()?;
    if json {
        println!("{}", serde_json::to_string_pretty(&config)?);
    } else {
        print!("{}", toml::to_string_pretty(&config)?);
    }
    Ok(())
}

pub fn config_list(context: &ProjectContext, json: bool) -> Result<()> {
    let config = context.load_config()?;
    let catalog = ConfigCatalog {
        settings: SETTING_SPECS
            .iter()
            .map(|spec| ConfigCatalogEntry {
                key: spec.key,
                aliases: spec.aliases,
                current: setting_current_value(&config, spec.key),
                values: spec.values,
                description: spec.description,
            })
            .collect(),
        capabilities: CAPABILITY_SPECS
            .iter()
            .map(|spec| ConfigCatalogEntry {
                key: spec.key,
                aliases: spec.aliases,
                current: capability_current_value(&config, spec.key).into(),
                values: spec.values,
                description: spec.description,
            })
            .collect(),
    };

    if json {
        println!("{}", serde_json::to_string_pretty(&catalog)?);
        return Ok(());
    }

    print_config_catalog_section(
        "SETTINGS",
        "Change with `bunbup config set KEY VALUE` or `bunbup config set KEY=VALUE`.",
        &catalog.settings,
    );
    println!();
    print_config_catalog_section(
        "CAPABILITIES",
        "Change with `bunbup config enable KEY` or `bunbup config disable KEY`.",
        &catalog.capabilities,
    );
    Ok(())
}

fn print_config_catalog_section(title: &str, usage: &str, entries: &[ConfigCatalogEntry]) {
    println!("{title}");
    println!("{usage}");
    for entry in entries {
        println!(
            "  {} = {}",
            entry.key,
            display_catalog_value(&entry.current)
        );
        println!("    values: {}", entry.values);
        if !entry.aliases.is_empty() {
            println!("    aliases: {}", entry.aliases.join(", "));
        }
        println!("    {}", entry.description);
    }
}

fn display_catalog_value(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(value) => value.clone(),
        serde_json::Value::Bool(value) => {
            if *value {
                "on".into()
            } else {
                "off".into()
            }
        }
        serde_json::Value::Array(values) => values
            .iter()
            .map(display_catalog_value)
            .collect::<Vec<_>>()
            .join(","),
        value => value.to_string(),
    }
}

fn setting_current_value(config: &Config, key: &str) -> serde_json::Value {
    match key {
        "storage.block_cache_mb" => config.storage.block_cache_mb.into(),
        "services.session_idle_ttl_secs" => config.services.session_idle_ttl_secs.into(),
        "services.max_sessions" => config.services.max_sessions.into(),
        "services.token" => config.services.token.clone().into(),
        "services.bind" => config.services.bind.clone().into(),
        "services.port" => config.services.port.into(),
        "watch.interval_secs" => config.watch.interval_secs.into(),
        "index.body.engine" => match config.index.body.engine {
            BodyEngine::Xberg => "xberg".into(),
            BodyEngine::Anydoc => "anydoc".into(),
        },
        "index.body.fallback" => config.index.body.fallback.into(),
        "extraction.ocr_languages" => config.extraction.ocr_languages.clone().into(),
        "index.extraction_workers" => config.index.extraction_workers.into(),
        "index.queue_capacity" => config.index.queue_capacity.into(),
        "storage.engine" => config.storage.engine.as_str().into(),
        "storage.write_batch_size" => config.storage.write_batch_size.into(),
        "index.writer.batch_records" => config.index.writer.batch_records.into(),
        "index.writer.batch_bytes_mb" => config.index.writer.batch_bytes_mb.into(),
        "index.writer.flush_interval_ms" => config.index.writer.flush_interval_ms.into(),
        _ => unreachable!("setting catalog contains an unsupported key: {key}"),
    }
}

fn capability_current_value(config: &Config, key: &str) -> bool {
    match key {
        "index.fulltext" => {
            config.index.fulltext.name
                && config.index.fulltext.directory
                && config.index.fulltext.metadata
        }
        "index.fulltext.name" => config.index.fulltext.name,
        "index.fulltext.directory" => config.index.fulltext.directory,
        "index.fulltext.metadata" => config.index.fulltext.metadata,
        "index.fulltext.body" => config.index.fulltext.body,
        "index.vector.identity" => config.index.vector.identity,
        "index.vector.body" => config.index.vector.body,
        "index.body" => config.index.body.enabled,
        "search.fulltext" => {
            config.search.fulltext.name
                && config.search.fulltext.directory
                && config.search.fulltext.metadata
        }
        "search.fulltext.name" => config.search.fulltext.name,
        "search.fulltext.directory" => config.search.fulltext.directory,
        "search.fulltext.metadata" => config.search.fulltext.metadata,
        "search.fulltext.body" => config.search.fulltext.body,
        "search.vector.identity" => config.search.vector.identity,
        "search.vector.body" => config.search.vector.body,
        "search.body" => config.search.body_enabled,
        "search.grep.body" => config.search.grep_body,
        "ocr" => config.extraction.ocr,
        _ => unreachable!("capability catalog contains an unsupported key: {key}"),
    }
}

pub fn config_capabilities(
    context: &ProjectContext,
    capabilities: &[String],
    enabled: bool,
) -> Result<()> {
    let mut config = context.load_config()?;
    let mut canonical_capabilities = Vec::with_capacity(capabilities.len());
    for capability in capabilities {
        canonical_capabilities.push(set_capability(&mut config, capability, enabled)?);
    }
    config.validate()?;
    config.save(&context.config_path())?;
    for capability in canonical_capabilities {
        println!(
            "{} {}",
            if enabled { "enabled" } else { "disabled" },
            capability
        );
    }
    println!("run `bunbup index` to apply pending index changes");
    Ok(())
}

pub fn config_set(
    context: &ProjectContext,
    key_or_assignment: &str,
    separate_value: Option<&str>,
) -> Result<()> {
    let (requested_key, value) = parse_config_assignment(key_or_assignment, separate_value)?;
    let spec = find_config_key_spec(SETTING_SPECS, requested_key).with_context(|| {
        format!("unknown setting {requested_key}; run `bunbup config list` to see supported keys")
    })?;
    let mut config = context.load_config()?;
    match spec.key {
        "storage.block_cache_mb" => {
            config.storage.block_cache_mb =
                value.parse().context("invalid storage.block_cache_mb")?;
        }
        "services.session_idle_ttl_secs" => {
            config.services.session_idle_ttl_secs = value
                .parse()
                .context("invalid services.session_idle_ttl_secs")?;
        }
        "services.max_sessions" => {
            config.services.max_sessions =
                value.parse().context("invalid services.max_sessions")?;
        }
        "services.token" => config.services.token = value.to_string(),
        "services.bind" => config.services.bind = value.to_string(),
        "services.port" => {
            config.services.port = value
                .parse()
                .with_context(|| format!("invalid services.port value: {value}"))?
        }
        "watch.interval_secs" => {
            config.watch.interval_secs = value
                .parse()
                .with_context(|| format!("invalid watch.interval_secs value: {value}"))?
        }
        "index.body.engine" => config.index.body.engine = value.parse()?,
        "index.body.fallback" => config.index.body.fallback = parse_bool(value)?,
        "extraction.ocr_languages" => {
            let languages: Vec<_> = value
                .split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(str::to_string)
                .collect();
            if languages.is_empty() {
                bail!("extraction.ocr_languages must contain at least one language");
            }
            config.extraction.ocr_languages = languages;
        }
        "index.extraction_workers" => {
            config.index.extraction_workers = value
                .parse()
                .with_context(|| format!("invalid index.extraction_workers value: {value}"))?;
        }
        "index.queue_capacity" => {
            config.index.queue_capacity = value
                .parse()
                .with_context(|| format!("invalid index.queue_capacity value: {value}"))?;
        }
        "storage.engine" => config.storage.engine = value.parse::<StorageEngine>()?,
        "storage.write_batch_size" => {
            config.storage.write_batch_size = value
                .parse()
                .with_context(|| format!("invalid storage.write_batch_size value: {value}"))?;
        }
        "index.writer.batch_records" => {
            config.index.writer.batch_records = value
                .parse()
                .with_context(|| format!("invalid index.writer.batch_records value: {value}"))?;
        }
        "index.writer.batch_bytes_mb" => {
            config.index.writer.batch_bytes_mb = value
                .parse()
                .with_context(|| format!("invalid index.writer.batch_bytes_mb value: {value}"))?;
        }
        "index.writer.flush_interval_ms" => {
            config.index.writer.flush_interval_ms = value.parse().with_context(|| {
                format!("invalid index.writer.flush_interval_ms value: {value}")
            })?;
        }
        _ => unreachable!("setting catalog contains an unsupported key: {}", spec.key),
    }
    config.validate()?;
    config.save(&context.config_path())?;
    println!("set {} = {value}", spec.key);
    Ok(())
}

fn parse_config_assignment<'a>(
    key_or_assignment: &'a str,
    separate_value: Option<&'a str>,
) -> Result<(&'a str, &'a str)> {
    let (key, value) = match separate_value {
        Some(_) if key_or_assignment.contains('=') => {
            bail!("use either KEY VALUE or KEY=VALUE, not both")
        }
        Some(value) => (key_or_assignment, value),
        None => key_or_assignment.split_once('=').with_context(|| {
            "missing setting value; use `bunbup config set KEY VALUE` or `bunbup config set KEY=VALUE`"
        })?,
    };
    let key = key.trim();
    let value = value.trim();
    if key.is_empty() || value.is_empty() {
        bail!("setting key and value must not be empty");
    }
    Ok((key, value))
}

fn find_config_key_spec(
    specs: &'static [ConfigKeySpec],
    requested_key: &str,
) -> Option<&'static ConfigKeySpec> {
    specs
        .iter()
        .find(|spec| spec.key == requested_key || spec.aliases.contains(&requested_key))
}

fn parse_bool(value: &str) -> Result<bool> {
    match value.to_ascii_lowercase().as_str() {
        "true" | "on" | "1" | "yes" => Ok(true),
        "false" | "off" | "0" | "no" => Ok(false),
        _ => bail!("expected true/on or false/off, got {value}"),
    }
}

fn set_capability(
    config: &mut Config,
    requested_capability: &str,
    enabled: bool,
) -> Result<&'static str> {
    let spec = find_config_key_spec(CAPABILITY_SPECS, requested_capability).with_context(|| {
        format!(
            "unknown capability {requested_capability}; run `bunbup config list` to see supported keys"
        )
    })?;
    match spec.key {
        "index.fulltext" => {
            config.index.fulltext.name = enabled;
            config.index.fulltext.directory = enabled;
            config.index.fulltext.metadata = enabled;
            if !enabled {
                config.search.fulltext.name = false;
                config.search.fulltext.directory = false;
                config.search.fulltext.metadata = false;
            }
        }
        "index.fulltext.name" => {
            config.index.fulltext.name = enabled;
            if !enabled {
                config.search.fulltext.name = false;
            }
        }
        "index.fulltext.directory" => {
            config.index.fulltext.directory = enabled;
            if !enabled {
                config.search.fulltext.directory = false;
            }
        }
        "index.fulltext.metadata" => {
            config.index.fulltext.metadata = enabled;
            if !enabled {
                config.search.fulltext.metadata = false;
            }
        }
        "index.fulltext.body" => {
            config.index.fulltext.body = enabled;
            if enabled {
                config.index.body.enabled = true;
            } else {
                config.search.fulltext.body = false;
            }
        }
        "index.vector.identity" => {
            config.index.vector.identity = enabled;
            if !enabled {
                config.search.vector.identity = false;
            }
        }
        "index.vector.body" => {
            config.index.vector.body = enabled;
            if enabled {
                config.index.body.enabled = true;
            } else {
                config.search.vector.body = false;
            }
        }
        "index.body" => {
            config.index.body.enabled = enabled;
            if !enabled {
                config.index.fulltext.body = false;
                config.index.vector.body = false;
                config.search.body_enabled = false;
                config.search.grep_body = false;
                config.search.fulltext.body = false;
                config.search.vector.body = false;
            }
        }
        "search.fulltext" => {
            config.search.fulltext.name = enabled;
            config.search.fulltext.directory = enabled;
            config.search.fulltext.metadata = enabled;
            if enabled {
                config.index.fulltext.name = true;
                config.index.fulltext.directory = true;
                config.index.fulltext.metadata = true;
            }
        }
        "search.fulltext.name" => {
            config.search.fulltext.name = enabled;
            if enabled {
                config.index.fulltext.name = true;
            }
        }
        "search.fulltext.directory" => {
            config.search.fulltext.directory = enabled;
            if enabled {
                config.index.fulltext.directory = true;
            }
        }
        "search.fulltext.metadata" => {
            config.search.fulltext.metadata = enabled;
            if enabled {
                config.index.fulltext.metadata = true;
            }
        }
        "search.fulltext.body" => {
            config.search.fulltext.body = enabled;
            if enabled {
                config.index.body.enabled = true;
                config.index.fulltext.body = true;
            }
        }
        "search.vector.identity" => {
            config.search.vector.identity = enabled;
            if enabled {
                config.index.vector.identity = true;
            }
        }
        "search.vector.body" => {
            config.search.vector.body = enabled;
            if enabled {
                config.index.body.enabled = true;
                config.index.vector.body = true;
            }
        }
        "search.body" => {
            config.search.body_enabled = enabled;
            if enabled {
                config.index.body.enabled = true;
                if !config.index.fulltext.body && !config.index.vector.body {
                    config.index.fulltext.body = true;
                }
                config.search.fulltext.body = config.index.fulltext.body;
                config.search.vector.body = config.index.vector.body;
                config.search.grep_body = true;
            } else {
                config.search.fulltext.body = false;
                config.search.vector.body = false;
                config.search.grep_body = false;
            }
        }
        "search.grep.body" => {
            config.search.grep_body = enabled;
            if enabled {
                config.index.body.enabled = true;
            }
        }
        "ocr" => config.extraction.ocr = enabled,
        _ => unreachable!(
            "capability catalog contains an unsupported key: {}",
            spec.key
        ),
    }
    Ok(spec.key)
}

pub async fn index(
    context: &ProjectContext,
    paths: Vec<PathBuf>,
    progress_mode: ProgressMode,
    progress_interval: u64,
) -> Result<()> {
    let config = context.load_config()?;
    let cancellation = CancellationToken::default();
    install_shutdown_handler(&cancellation)?;
    let session = ProgressSession::start(
        &context.data_dir(&config),
        progress_mode,
        progress_interval,
        config.index.extraction_workers,
        config.index.queue_capacity,
    )?;
    let control = indexer::RunControl::new(cancellation, session.tracker());
    let result = indexer::run_with_control(context, &config, &paths, control).await;
    let report = match result {
        Ok(report) => report,
        Err(error) => {
            let _ = session.finish("failed", Some(format!("{error:#}")));
            return Err(error);
        }
    };
    let final_state = if report.cancelled {
        "cancelled"
    } else if report.failed > 0 {
        "failed"
    } else {
        "completed"
    };
    session.finish(final_state, None)?;
    println!("generation: {}", report.generation);
    println!(
        "discovered={} indexed={} unchanged={} removed={} failed={} cancelled={} workers={} queue={} engine={} write_batch={}",
        report.discovered,
        report.indexed,
        report.unchanged,
        report.removed,
        report.failed,
        report.cancelled,
        report.extraction_workers,
        report.queue_capacity,
        report.storage_engine,
        report.write_batch_size
    );
    for failure in &report.failures {
        eprintln!("failed: {failure}");
    }
    if report.failed > 0 {
        bail!("indexing completed with {} failed file(s)", report.failed);
    }
    if report.cancelled {
        println!("indexing stopped after active files completed");
    }
    Ok(())
}

pub async fn watch(
    context: &ProjectContext,
    interval_override: Option<u64>,
    progress_mode: ProgressMode,
    progress_interval: u64,
) -> Result<()> {
    let cancellation = CancellationToken::default();
    install_shutdown_handler(&cancellation)?;
    watch_with_shutdown(
        context,
        interval_override,
        cancellation,
        progress_mode,
        progress_interval,
        true,
    )
    .await
}

pub async fn watch_with_shutdown(
    context: &ProjectContext,
    interval_override: Option<u64>,
    cancellation: CancellationToken,
    progress_mode: ProgressMode,
    progress_interval: u64,
    announce: bool,
) -> Result<()> {
    use std::time::{Duration, Instant};

    let configured = context.load_config()?;
    let interval_secs = interval_override.unwrap_or(configured.watch.interval_secs);
    if interval_secs == 0 {
        bail!("watch interval must be greater than zero");
    }

    if announce {
        println!("watching: {}", context.root.display());
        println!("interval: {interval_secs}s");
        println!("stop: Ctrl-C");
    }

    loop {
        let config = context.load_config()?;
        let started_at = now_ms();
        let session = ProgressSession::start(
            &context.data_dir(&config),
            progress_mode,
            progress_interval,
            config.index.extraction_workers,
            config.index.queue_capacity,
        )?;
        let control = indexer::RunControl::new(cancellation.clone(), session.tracker());
        match indexer::run_with_control(context, &config, &[], control).await {
            Ok(report) => {
                let final_state = if report.cancelled {
                    "cancelled"
                } else if report.failed > 0 {
                    "failed"
                } else {
                    "completed"
                };
                session.finish(final_state, None)?;
                println!(
                    "scan={} generation={} discovered={} indexed={} unchanged={} removed={} failed={} cancelled={} workers={} queue={}",
                    started_at,
                    report.generation,
                    report.discovered,
                    report.indexed,
                    report.unchanged,
                    report.removed,
                    report.failed,
                    report.cancelled,
                    report.extraction_workers,
                    report.queue_capacity
                );
                for failure in report.failures {
                    eprintln!("failed: {failure}");
                }
            }
            Err(error) => {
                let _ = session.finish("failed", Some(format!("{error:#}")));
                eprintln!("scan={started_at} failed: {error:#}");
            }
        }

        if cancellation.is_cancelled() {
            println!("watch stopped");
            return Ok(());
        }
        let deadline = Instant::now() + Duration::from_secs(interval_secs);
        while !cancellation.is_cancelled() && Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            std::thread::sleep(remaining.min(Duration::from_millis(250)));
        }
        if cancellation.is_cancelled() {
            println!("watch stopped");
            return Ok(());
        }
    }
}

pub async fn search(
    context: &ProjectContext,
    query: String,
    mode: SearchMode,
    body_override: Option<bool>,
    limit: usize,
    explain: bool,
    json: bool,
) -> Result<()> {
    let config = context.load_config()?;
    let body_enabled = body_override.unwrap_or(config.search.body_enabled);
    let results =
        search_engine::search(context, &config, &query, mode, body_enabled, limit, explain).await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&results)?);
        return Ok(());
    }
    for result in results {
        println!(
            "{:.5}\t{}\t[{}]",
            result.score,
            result.path,
            result.channels.join(",")
        );
        if !result.tags.is_empty() {
            println!("  tags: {}", result.tags.join(", "));
        }
        if let Some(snippet) = result.snippet {
            let line = result
                .line_start
                .map(|value| format!("line {value}: "))
                .unwrap_or_default();
            println!("  {line}{}", single_line(&snippet));
        }
        if let Some(explanation) = result.explanation {
            for item in explanation {
                println!("  why: {item}");
            }
        }
    }
    Ok(())
}

pub async fn grep(
    context: &ProjectContext,
    pattern: String,
    fixed: bool,
    ignore_case: bool,
    context_lines: usize,
    limit: usize,
    json: bool,
) -> Result<()> {
    let config = context.load_config()?;
    if !config.index.body.enabled {
        bail!("body retrieval is unavailable; enable index.body and run `bunbup index`");
    }
    if !config.search.grep_body {
        bail!("body grep retrieval is disabled; enable search.grep.body");
    }
    let database = Database::open_active_with_cache(
        &context.data_dir(&config),
        config.storage.lock_timeout_secs,
        config.storage.block_cache_mb,
    )
    .await?;
    let files = database.list_files().await?;
    let results =
        search_engine::grep_files(&files, &pattern, fixed, ignore_case, context_lines, limit)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&results)?);
    } else {
        for result in results {
            println!("{}:{}", result.path, result.line);
            println!("  {}", single_line(&result.snippet));
        }
    }
    Ok(())
}

pub async fn status(context: &ProjectContext, json: bool) -> Result<()> {
    let config = context.load_config()?;
    let data_dir = context.data_dir(&config);
    let index = crate::progress::read_state(&data_dir)?;
    if index
        .as_ref()
        .is_some_and(|state| state.is_running() && crate::daemon::process_is_running(state.pid))
    {
        let report = ProjectStatus::indexing(index);
        print_project_status(&report, json)?;
        return Ok(());
    }
    let database = Database::open_active_with_cache(
        &data_dir,
        config.storage.lock_timeout_secs,
        config.storage.block_cache_mb,
    )
    .await?;
    let database_report = database.status().await?;
    let report = ProjectStatus::ready(index, database_report);
    print_project_status(&report, json)
}

#[derive(Serialize)]
struct ProjectStatus {
    index: Option<IndexState>,
    generation: Option<String>,
    storage_engine: Option<String>,
    files: Option<usize>,
    chunks: Option<usize>,
    identity_embeddings: Option<usize>,
    content_embeddings: Option<usize>,
}

impl ProjectStatus {
    fn indexing(index: Option<IndexState>) -> Self {
        Self {
            index,
            generation: None,
            storage_engine: None,
            files: None,
            chunks: None,
            identity_embeddings: None,
            content_embeddings: None,
        }
    }

    fn ready(index: Option<IndexState>, report: crate::model::StatusReport) -> Self {
        Self {
            index,
            generation: Some(report.generation),
            storage_engine: Some(report.storage_engine),
            files: Some(report.files),
            chunks: Some(report.chunks),
            identity_embeddings: Some(report.identity_embeddings),
            content_embeddings: Some(report.content_embeddings),
        }
    }
}

fn print_project_status(report: &ProjectStatus, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    if let Some(index) = &report.index {
        println!("index state: {}", index.state);
        println!(
            "index progress: {}/{} indexed={} unchanged={} failed={} stage={}",
            index.completed, index.total, index.indexed, index.unchanged, index.failed, index.stage
        );
        if index.is_running() && report.generation.is_none() {
            println!("database counts: unavailable while indexing");
            return Ok(());
        }
    }
    println!(
        "generation: {}",
        report.generation.as_deref().unwrap_or("-")
    );
    println!(
        "storage engine: {}",
        report.storage_engine.as_deref().unwrap_or("-")
    );
    println!("files: {}", report.files.unwrap_or_default());
    println!("chunks: {}", report.chunks.unwrap_or_default());
    println!(
        "identity embeddings: {}",
        report.identity_embeddings.unwrap_or_default()
    );
    println!(
        "content embeddings: {}",
        report.content_embeddings.unwrap_or_default()
    );
    Ok(())
}

fn install_shutdown_handler(cancellation: &CancellationToken) -> Result<()> {
    let flag = cancellation.flag();
    ctrlc::set_handler(move || flag.store(true, std::sync::atomic::Ordering::SeqCst))
        .context("cannot install shutdown signal handler")?;
    Ok(())
}

pub async fn lint(context: &ProjectContext) -> Result<()> {
    let config = context.load_config()?;
    config.validate()?;
    let data_dir = context.data_dir(&config);
    let generation = active_generation(&data_dir)?;
    let database = Database::open_active_with_cache(
        &data_dir,
        config.storage.lock_timeout_secs,
        config.storage.block_cache_mb,
    )
    .await?;
    let files = database.list_files().await?;
    let mut problems = Vec::new();
    for file in &files {
        if !PathBuf::from(&file.path).exists() {
            problems.push(format!("source is missing: {}", file.path));
        }
        if !file.cache_path.is_empty() && !PathBuf::from(&file.cache_path).exists() {
            problems.push(format!("extracted cache is missing: {}", file.cache_path));
        }
    }
    if !problems.is_empty() {
        for problem in &problems {
            eprintln!("lint: {problem}");
        }
        bail!("lint found {} problem(s)", problems.len());
    }
    println!("ok: config version {}", config.version);
    println!("ok: active generation {generation}");
    println!("ok: {} indexed file(s)", files.len());
    Ok(())
}

pub async fn model_pull(context: &ProjectContext, llm: bool) -> Result<()> {
    let config = context.load_config()?;
    if llm {
        crate::llm::pull_model(&config.enrichment).await?;
        println!("model: {}", config.enrichment.llm_model);
        println!("provider: {}", config.enrichment.llm_provider);
        println!("endpoint: {}", config.enrichment.llm_endpoint);
        return Ok(());
    }
    let model_dir = context.data_dir(&config).join("models/fastembed");
    let mut provider = FastEmbedProvider::load(&config.embedding, &model_dir, true)?;
    let vector = provider.embed(vec!["BunBup model verification".to_string()])?;
    println!("model: {}", provider.model_name());
    println!("dimension: {}", vector.first().map(Vec::len).unwrap_or(0));
    println!("cache: {}", model_dir.display());
    Ok(())
}

fn write_control_file(path: &std::path::Path, content: &str, force: bool) -> Result<()> {
    if path.exists() && !force {
        return Ok(());
    }
    fs::write(path, content).with_context(|| format!("cannot write {}", path.display()))?;
    Ok(())
}

fn single_line(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}
