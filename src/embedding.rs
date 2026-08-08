use std::{
    env, fs,
    fs::OpenOptions,
    io::Write,
    path::{Path, PathBuf},
    thread,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use fastembed::{
    EmbeddingModel, InitOptionsUserDefined, Pooling, TextEmbedding, TokenizerFiles,
    UserDefinedEmbeddingModel,
};
use ureq::Agent;

use crate::config::EmbeddingConfig;

pub trait EmbeddingProvider {
    fn model_name(&self) -> &str;
    fn dimension(&self) -> usize;
    fn embed(&mut self, texts: Vec<String>) -> Result<Vec<Vec<f32>>>;
}

pub struct FastEmbedProvider {
    model: TextEmbedding,
    model_name: String,
    dimension: usize,
    batch_size: usize,
}

impl FastEmbedProvider {
    pub fn load(config: &EmbeddingConfig, cache_dir: &Path, show_progress: bool) -> Result<Self> {
        if config.provider != "fastembed" {
            bail!("unsupported embedding provider: {}", config.provider);
        }
        if config.variant != "AllMiniLML6V2" && config.variant != "AllMiniLML6V2Q" {
            bail!("unsupported fastembed variant: {}", config.variant);
        }
        let runtime_library = crate::runtime::resolve_onnx_runtime_library()?;
        ort::init_from(&runtime_library)
            .with_context(|| {
                format!(
                    "cannot load ONNX Runtime from {}",
                    runtime_library.display()
                )
            })?
            .commit();
        fs::create_dir_all(cache_dir)?;
        let variant = if config.variant == "AllMiniLML6V2Q" {
            EmbeddingModel::AllMiniLML6V2Q
        } else {
            EmbeddingModel::AllMiniLML6V2
        };
        let model_files = download_model(&variant, cache_dir, show_progress)?;
        let tokenizer_files = TokenizerFiles {
            tokenizer_file: read_model_file(&model_files.root.join("tokenizer.json"))?,
            config_file: read_model_file(&model_files.root.join("config.json"))?,
            special_tokens_map_file: read_model_file(
                &model_files.root.join("special_tokens_map.json"),
            )?,
            tokenizer_config_file: read_model_file(
                &model_files.root.join("tokenizer_config.json"),
            )?,
        };
        let pooling = TextEmbedding::get_default_pooling_method(&variant).unwrap_or(Pooling::Mean);
        let quantization = TextEmbedding::get_quantization_mode(&variant);
        let user_model = UserDefinedEmbeddingModel::new(
            read_model_file(&model_files.root.join(model_files.model_file))?,
            tokenizer_files,
        )
        .with_pooling(pooling)
        .with_quantization(quantization);
        let mut options = InitOptionsUserDefined::new();
        if config.threads > 0 {
            options = options.with_intra_threads(config.threads);
        }
        let model = TextEmbedding::try_new_from_user_defined(user_model, options)
            .context("cannot load embedding model")?;
        Ok(Self {
            model,
            model_name: config.model.clone(),
            dimension: config.dimension,
            batch_size: config.batch_size,
        })
    }
}

const MODEL_DOWNLOAD_RETRIES: usize = 5;
const MODEL_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(15 * 60);

struct DownloadedModel {
    root: PathBuf,
    model_file: String,
}

fn download_model(
    variant: &EmbeddingModel,
    default_cache_dir: &Path,
    show_progress: bool,
) -> Result<DownloadedModel> {
    let model_info = TextEmbedding::get_model_info(variant)?;
    let cache_dir = env::var_os("HF_HOME")
        .map(Into::into)
        .unwrap_or_else(|| default_cache_dir.to_path_buf());
    let endpoint = env::var("HF_ENDPOINT").unwrap_or_else(|_| "https://huggingface.co".to_string());
    let model_root = cache_dir
        .join("bunbup")
        .join(model_info.model_code.replace('/', "--"));
    let agent: Agent = Agent::config_builder()
        .max_redirects(10)
        .timeout_connect(Some(Duration::from_secs(30)))
        .timeout_recv_response(Some(Duration::from_secs(30)))
        .timeout_recv_body(Some(MODEL_DOWNLOAD_TIMEOUT))
        .build()
        .into();

    let mut files = vec![
        model_info.model_file.as_str(),
        "tokenizer.json",
        "config.json",
        "special_tokens_map.json",
        "tokenizer_config.json",
    ];
    files.extend(model_info.additional_files.iter().map(String::as_str));
    for file in files {
        let url = format!(
            "{}/{}/resolve/main/{file}",
            endpoint.trim_end_matches('/'),
            model_info.model_code
        );
        download_file(&agent, &url, &model_root.join(file), show_progress)?;
    }
    Ok(DownloadedModel {
        root: model_root,
        model_file: model_info.model_file.clone(),
    })
}

fn download_file(agent: &Agent, url: &str, destination: &Path, show_progress: bool) -> Result<()> {
    if destination.is_file() {
        return Ok(());
    }
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("cannot create model cache directory {}", parent.display()))?;
    }
    let part_path = part_path(destination);
    for attempt in 0..=MODEL_DOWNLOAD_RETRIES {
        let offset = fs::metadata(&part_path)
            .map(|metadata| metadata.len())
            .unwrap_or(0);
        if show_progress {
            eprintln!(
                "downloading {} (attempt {}/{}, resume at {} bytes)",
                destination
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("model file"),
                attempt + 1,
                MODEL_DOWNLOAD_RETRIES + 1,
                offset
            );
        }
        match download_file_once(agent, url, &part_path, destination, offset) {
            Ok(()) => return Ok(()),
            Err(error) if attempt < MODEL_DOWNLOAD_RETRIES => {
                eprintln!("download interrupted: {error:#}; retrying");
                thread::sleep(Duration::from_millis(300 * 2_u64.pow(attempt as u32)));
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "cannot download {} after {} attempts",
                        destination.display(),
                        MODEL_DOWNLOAD_RETRIES + 1
                    )
                });
            }
        }
    }
    unreachable!()
}

fn download_file_once(
    agent: &Agent,
    url: &str,
    part_path: &Path,
    destination: &Path,
    offset: u64,
) -> Result<()> {
    let mut request = agent.get(url);
    if offset > 0 {
        request = request.header("Range", format!("bytes={offset}-"));
    }
    let mut response = match request.call() {
        Ok(response) => response,
        Err(ureq::Error::StatusCode(416)) if offset > 0 => {
            fs::remove_file(part_path).with_context(|| {
                format!("cannot reset invalid partial file {}", part_path.display())
            })?;
            bail!("server rejected the partial download; restarting from byte 0");
        }
        Err(error) => return Err(error).context("model download request failed"),
    };
    let append = offset > 0 && response.status().as_u16() == 206;
    let start = if append { offset } else { 0 };
    let expected_total = content_range_total(
        response
            .headers()
            .get("content-range")
            .and_then(|value| value.to_str().ok()),
    )
    .or_else(|| {
        response
            .body()
            .content_length()
            .map(|length| start + length)
    });

    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .append(append)
        .truncate(!append)
        .open(part_path)
        .with_context(|| format!("cannot open partial model file {}", part_path.display()))?;
    std::io::copy(&mut response.body_mut().as_reader(), &mut file)
        .context("model download stream ended early")?;
    file.flush()?;
    let actual = file.metadata()?.len();
    if let Some(expected) = expected_total
        && actual != expected
    {
        bail!("model download is incomplete: expected {expected} bytes, received {actual}");
    }
    drop(file);
    fs::rename(part_path, destination).with_context(|| {
        format!(
            "cannot finalize model file {} as {}",
            part_path.display(),
            destination.display()
        )
    })?;
    Ok(())
}

fn content_range_total(value: Option<&str>) -> Option<u64> {
    value?
        .rsplit_once('/')
        .and_then(|(_, total)| total.parse().ok())
}

fn part_path(destination: &Path) -> PathBuf {
    let mut path = destination.as_os_str().to_os_string();
    path.push(".part");
    path.into()
}

fn read_model_file(path: &Path) -> Result<Vec<u8>> {
    fs::read(path).with_context(|| format!("cannot read model file {}", path.display()))
}

impl EmbeddingProvider for FastEmbedProvider {
    fn model_name(&self) -> &str {
        &self.model_name
    }

    fn dimension(&self) -> usize {
        self.dimension
    }

    fn embed(&mut self, texts: Vec<String>) -> Result<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let embeddings = self
            .model
            .embed(texts, Some(self.batch_size))
            .context("embedding inference failed")?;
        if embeddings
            .iter()
            .any(|embedding| embedding.len() != self.dimension)
        {
            bail!("embedding model returned an unexpected dimension");
        }
        Ok(embeddings)
    }
}

pub fn cosine_similarity(left: &[f32], right: &[f32]) -> f32 {
    let mut dot = 0.0;
    let mut left_norm = 0.0;
    let mut right_norm = 0.0;
    for (a, b) in left.iter().zip(right) {
        dot += a * b;
        left_norm += a * a;
        right_norm += b * b;
    }
    if left_norm == 0.0 || right_norm == 0.0 {
        0.0
    } else {
        dot / (left_norm.sqrt() * right_norm.sqrt())
    }
}

pub fn mean_vector(vectors: &[Vec<f32>], dimension: usize) -> Vec<f32> {
    let mut mean = vec![0.0; dimension];
    if vectors.is_empty() {
        return mean;
    }
    for vector in vectors {
        for (target, value) in mean.iter_mut().zip(vector) {
            *target += value;
        }
    }
    let count = vectors.len() as f32;
    for value in &mut mean {
        *value /= count;
    }
    mean
}
