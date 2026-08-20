use std::{
    collections::HashMap,
    convert::Infallible,
    fs,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use axum::{
    Json, Router,
    body::Body,
    extract::{Query, State},
    http::{Request, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response, Sse, sse::Event},
    routing::{get, post},
};
use fs2::FileExt;
use futures::{StreamExt, channel::mpsc};
use percent_encoding::{NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use rmcp::{
    ServiceExt,
    handler::server::wrapper::{Json as ToolJson, Parameters},
    model::{ClientJsonRpcMessage, ServerJsonRpcMessage},
    schemars, tool, tool_router,
    transport::{
        stdio,
        streamable_http_server::{
            StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
        },
    },
};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, RwLock};

use crate::{
    cli::SearchMode, commands, config::ProjectContext, database::Database, indexer, search,
};

#[derive(Clone)]
struct Runtime {
    context: ProjectContext,
    database: Database,
    scan_lock: Arc<Mutex<()>>,
    _project_lock: Arc<fs::File>,
}

impl Runtime {
    async fn open(context: ProjectContext) -> Result<Self> {
        let config = context.load_config()?;
        let runtime_dir = context.data_dir(&config).join("runtime");
        fs::create_dir_all(&runtime_dir)?;
        let project_lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(runtime_dir.join("daemon.lock"))?;
        project_lock
            .try_lock_exclusive()
            .context("another daemon or MCP service already owns this project")?;
        let database = Database::open_or_create_active(
            &context.data_dir(&config),
            config.storage.lock_timeout_secs,
            config.storage.engine,
        )
        .await?;
        Ok(Self {
            context,
            database,
            scan_lock: Arc::new(Mutex::new(())),
            _project_lock: Arc::new(project_lock),
        })
    }

    fn start_scanner(&self) {
        let this = self.clone();
        tokio::spawn(async move {
            loop {
                let interval = this
                    .context
                    .load_config()
                    .map(|c| c.watch.interval_secs)
                    .unwrap_or(60);
                let _guard = this.scan_lock.lock().await;
                let result = match this.context.load_config() {
                    Ok(config) => indexer::run_with_control(
                        &this.context,
                        &config,
                        &[],
                        indexer::RunControl {
                            database: Some(this.database.clone()),
                            ..Default::default()
                        },
                    )
                    .await
                    .map(|_| ()),
                    Err(error) => Err(error),
                };
                if let Err(error) = result {
                    eprintln!("scheduled index failed: {error:#}");
                }
                drop(_guard);
                tokio::time::sleep(Duration::from_secs(interval)).await;
            }
        });
    }
}

#[derive(Clone)]
struct BunBupMcp {
    runtime: Runtime,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct SearchInput {
    query: String,
    #[serde(default = "default_limit")]
    limit: usize,
    #[serde(default)]
    body: bool,
}
#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ListInput {
    #[serde(default)]
    offset: usize,
    #[serde(default = "default_limit")]
    limit: usize,
}
#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ReadInput {
    file_id: String,
    #[serde(default)]
    offset: usize,
    #[serde(default = "default_read_limit")]
    limit: usize,
}
fn default_limit() -> usize {
    20
}
fn default_read_limit() -> usize {
    64 * 1024
}

#[derive(Debug, Serialize, schemars::JsonSchema)]
struct ToolOutput {
    data: serde_json::Value,
}

#[tool_router(server_handler)]
impl BunBupMcp {
    #[tool(
        description = "Search indexed files by name, path, metadata, extracted text, and enabled vectors"
    )]
    async fn search_files(
        &self,
        Parameters(input): Parameters<SearchInput>,
    ) -> ToolJson<ToolOutput> {
        let result = async {
            let config = self.runtime.context.load_config()?;
            let rows = search::search_with_database(
                &self.runtime.context,
                &config,
                &input.query,
                SearchMode::Hybrid,
                input.body,
                input.limit.clamp(1, 200),
                false,
                Some(&self.runtime.database),
            )
            .await?;
            Ok::<_, anyhow::Error>(serde_json::to_value(rows)?)
        }
        .await;
        ToolJson(ToolOutput {
            data: result.unwrap_or_else(|e| serde_json::json!({"error": format!("{e:#}") })),
        })
    }

    #[tool(description = "List indexed files with stable offset and limit pagination")]
    async fn list_files(&self, Parameters(input): Parameters<ListInput>) -> ToolJson<ToolOutput> {
        let result = async {
            let total = self.runtime.database.status().await?.files;
            let files = self
                .runtime
                .database
                .list_files_page(input.offset, input.limit.clamp(1, 200))
                .await?;
            Ok::<_, anyhow::Error>(
                serde_json::json!({"total": total, "offset": input.offset, "files": files}),
            )
        }
        .await;
        ToolJson(ToolOutput {
            data: result.unwrap_or_else(|e| serde_json::json!({"error": format!("{e:#}") })),
        })
    }

    #[tool(
        description = "Read an indexed file by file_id; extracted text is preferred for documents"
    )]
    async fn read_file(&self, Parameters(input): Parameters<ReadInput>) -> ToolJson<ToolOutput> {
        let result =
            read_indexed_file(&self.runtime, &input.file_id, input.offset, input.limit).await;
        ToolJson(ToolOutput {
            data: result.unwrap_or_else(|e| serde_json::json!({"error": format!("{e:#}") })),
        })
    }

    #[tool(description = "Return index generation, storage engine, file and chunk counts")]
    async fn index_status(&self) -> ToolJson<ToolOutput> {
        let result = async {
            Ok::<_, anyhow::Error>(serde_json::to_value(self.runtime.database.status().await?)?)
        }
        .await;
        ToolJson(ToolOutput {
            data: result.unwrap_or_else(|e| serde_json::json!({"error": format!("{e:#}") })),
        })
    }
}

async fn read_indexed_file(
    runtime: &Runtime,
    file_id: &str,
    offset: usize,
    limit: usize,
) -> Result<serde_json::Value> {
    let context = &runtime.context;
    let config = context.load_config()?;
    let file = runtime
        .database
        .get_file(file_id)
        .await?
        .with_context(|| format!("unknown file_id {file_id}"))?;
    let path = PathBuf::from(&file.path)
        .canonicalize()
        .with_context(|| format!("cannot resolve indexed file {}", file.path))?;
    let allowed = context
        .source_roots(&config, &[])
        .into_iter()
        .filter_map(|p| p.canonicalize().ok())
        .any(|root| path.starts_with(root));
    if !allowed {
        bail!("indexed path is outside configured source roots");
    }
    let source = if !file.cache_path.is_empty() && Path::new(&file.cache_path).is_file() {
        PathBuf::from(&file.cache_path)
    } else {
        path
    };
    let bytes = tokio::fs::read(&source).await?;
    let text = String::from_utf8_lossy(&bytes);
    let start = offset.min(text.len());
    let mut end = start
        .saturating_add(limit.clamp(1, 256 * 1024))
        .min(text.len());
    while end > start && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut start_boundary = start;
    while start_boundary < end && !text.is_char_boundary(start_boundary) {
        start_boundary += 1;
    }
    Ok(
        serde_json::json!({"file_id": file.file_id, "path": file.path, "offset": start_boundary, "next_offset": end, "eof": end == text.len(), "text": &text[start_boundary..end]}),
    )
}

pub async fn serve_stdio(context: ProjectContext) -> Result<()> {
    BunBupMcp {
        runtime: Runtime::open(context).await?,
    }
    .serve(stdio())
    .await?
    .waiting()
    .await?;
    Ok(())
}

#[derive(Clone)]
struct Auth(String);
async fn authorize(State(auth): State<Auth>, request: Request<Body>, next: Next) -> Response {
    if auth.0.is_empty() {
        return next.run(request).await;
    }
    let supplied = request
        .uri()
        .query()
        .and_then(|q| q.split('&').find_map(|p| p.strip_prefix("token=")))
        .map(|v| percent_decode_str(v).decode_utf8_lossy())
        .unwrap_or_default();
    if supplied != auth.0 {
        return (StatusCode::UNAUTHORIZED, "invalid token").into_response();
    }
    next.run(request).await
}

type Sessions = Arc<RwLock<HashMap<String, mpsc::UnboundedSender<ClientJsonRpcMessage>>>>;
#[derive(Clone)]
struct SseState {
    server: BunBupMcp,
    sessions: Sessions,
    token: String,
    base: String,
}

async fn sse_open(
    State(state): State<SseState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !state.token.is_empty() && query.get("token") != Some(&state.token) {
        return (StatusCode::UNAUTHORIZED, "invalid token").into_response();
    }
    let id = uuid::Uuid::new_v4().to_string();
    let (client_tx, client_rx) = mpsc::unbounded::<ClientJsonRpcMessage>();
    let (server_tx, server_rx) = mpsc::unbounded::<ServerJsonRpcMessage>();
    state.sessions.write().await.insert(id.clone(), client_tx);
    let server = state.server.clone();
    tokio::spawn(async move {
        if let Ok(service) = server.serve((server_tx, client_rx)).await {
            let _ = service.waiting().await;
        }
    });
    let endpoint = format!(
        "{}/message?sessionId={id}{}",
        state.base,
        if state.token.is_empty() {
            String::new()
        } else {
            format!(
                "&token={}",
                utf8_percent_encode(&state.token, NON_ALPHANUMERIC)
            )
        }
    );
    let first = futures::stream::once(async move {
        Ok::<Event, Infallible>(Event::default().event("endpoint").data(endpoint))
    });
    let messages = server_rx.map(|message| {
        Ok::<Event, Infallible>(
            Event::default()
                .event("message")
                .json_data(message)
                .unwrap_or_default(),
        )
    });
    Sse::new(first.chain(messages))
        .keep_alive(axum::response::sse::KeepAlive::default())
        .into_response()
}

async fn sse_message(
    State(state): State<SseState>,
    Query(query): Query<HashMap<String, String>>,
    Json(message): Json<ClientJsonRpcMessage>,
) -> Response {
    if !state.token.is_empty() && query.get("token") != Some(&state.token) {
        return (StatusCode::UNAUTHORIZED, "invalid token").into_response();
    }
    let Some(id) = query.get("sessionId") else {
        return (StatusCode::BAD_REQUEST, "missing sessionId").into_response();
    };
    let Some(mut sender) = state.sessions.read().await.get(id).cloned() else {
        return (StatusCode::NOT_FOUND, "unknown session").into_response();
    };
    match futures::SinkExt::send(&mut sender, message).await {
        Ok(()) => StatusCode::ACCEPTED.into_response(),
        Err(_) => (StatusCode::GONE, "session closed").into_response(),
    }
}

fn project_router(runtime: Runtime, token: String, prefix: &str, bind: &str, port: u16) -> Router {
    let server = BunBupMcp { runtime };
    // rmcp defaults to loopback-only Host validation to prevent DNS rebinding.
    // A wildcard listener is an explicit remote-service opt-in, so accept the
    // client's actual Host and rely on the configured token for authorization.
    let http_config = if bind == "0.0.0.0" || bind == "::" {
        StreamableHttpServerConfig::default()
            .with_json_response(true)
            .disable_allowed_hosts()
    } else {
        StreamableHttpServerConfig::default()
            .with_json_response(true)
            .with_allowed_hosts([
                "localhost",
                "127.0.0.1",
                "::1",
                bind,
                &format!("{bind}:{port}"),
            ])
    };
    let stream = StreamableHttpService::new(
        {
            let server = server.clone();
            move || Ok(server.clone())
        },
        LocalSessionManager::default().into(),
        http_config,
    );
    let auth = Auth(token.clone());
    let mcp = Router::new()
        .nest_service("/mcp", stream)
        .layer(middleware::from_fn_with_state(auth, authorize));
    let sse_state = SseState {
        server,
        sessions: Arc::new(RwLock::new(HashMap::new())),
        token,
        base: prefix.to_string(),
    };
    mcp.route("/sse", get(sse_open))
        .route("/message", post(sse_message))
        .with_state(sse_state)
}

async fn bind_listener(
    bind: &str,
    requested: Option<u16>,
    saved: u16,
) -> Result<(tokio::net::TcpListener, u16)> {
    let ip: IpAddr = bind
        .parse()
        .with_context(|| format!("invalid bind address {bind}"))?;
    let ports: Vec<u16> = requested.map(|p| vec![p]).unwrap_or_else(|| {
        (saved.max(10604)..=u16::MAX)
            .chain(10604..saved.max(10604))
            .collect()
    });
    for port in ports {
        if let Ok(listener) = tokio::net::TcpListener::bind(SocketAddr::new(ip, port)).await {
            return Ok((listener, port));
        }
    }
    bail!("no available port (requested {:?})", requested)
}

pub async fn serve_project(
    context: ProjectContext,
    bind: &str,
    port: Option<u16>,
    token: Option<String>,
) -> Result<()> {
    let mut config = context.load_config()?;
    let (listener, selected) = bind_listener(bind, port, config.services.port).await?;
    config.services.port = selected;
    config.services.bind = bind.into();
    if let Some(value) = token {
        config.services.token = value;
    }
    config.save(&context.config_path())?;
    let runtime = Runtime::open(context).await?;
    runtime.start_scanner();
    println!("BunBup MCP listening on http://{bind}:{selected}/mcp (legacy SSE: /sse)");
    axum::serve(
        listener,
        project_router(runtime, config.services.token, "", bind, selected),
    )
    .await?;
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
struct Registry {
    bind: String,
    port: u16,
    indexes: Vec<RegistryIndex>,
}
impl Default for Registry {
    fn default() -> Self {
        Self {
            bind: "127.0.0.1".into(),
            port: 10604,
            indexes: Vec::new(),
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
struct RegistryIndex {
    name: String,
    project: PathBuf,
    #[serde(default)]
    token: String,
}

fn load_registry(path: &Path) -> Result<Registry> {
    if !path.exists() {
        return Ok(Registry::default());
    }
    Ok(toml::from_str(&fs::read_to_string(path)?)?)
}
fn save_registry(path: &Path, value: &Registry) -> Result<()> {
    let parent = path.parent().context("registry has no parent")?;
    fs::create_dir_all(parent)?;
    let tmp = parent.join("server.toml.tmp");
    fs::write(&tmp, toml::to_string_pretty(value)?)?;
    fs::rename(tmp, path)?;
    Ok(())
}

pub async fn registry_add(
    path: &Path,
    directory: PathBuf,
    name: Option<String>,
    token: String,
) -> Result<()> {
    let project = directory.canonicalize()?;
    let context = ProjectContext::new(project.clone(), None)?;
    if !context.config_path().exists() {
        commands::init(
            &context,
            commands::InitOptions {
                sources: Vec::new(),
                body: false,
                body_engine: crate::config::BodyEngine::Xberg,
                body_fallback: true,
                ocr: false,
                no_fulltext: false,
                vector: false,
                force: false,
            },
        )
        .await?;
    }
    let name = name.unwrap_or_else(|| {
        project
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    });
    if name.is_empty() || name.contains('/') {
        bail!("index name must be a non-empty path segment");
    }
    let mut registry = load_registry(path)?;
    if registry.indexes.iter().any(|i| i.name == name) {
        bail!("index {name} is already registered");
    }
    registry.indexes.push(RegistryIndex {
        name: name.clone(),
        project,
        token,
    });
    save_registry(path, &registry)?;
    reload_if_running();
    println!("added {name}");
    Ok(())
}
pub fn registry_list(path: &Path) -> Result<()> {
    for item in load_registry(path)?.indexes {
        println!(
            "{}\t{}\t{}",
            item.name,
            item.project.display(),
            if item.token.is_empty() {
                "anonymous"
            } else {
                "token"
            }
        );
    }
    Ok(())
}
pub fn registry_remove(path: &Path, name: &str) -> Result<()> {
    let mut r = load_registry(path)?;
    let old = r.indexes.len();
    r.indexes.retain(|i| i.name != name);
    if old == r.indexes.len() {
        bail!("index {name} is not registered");
    }
    save_registry(path, &r)?;
    reload_if_running();
    println!("removed {name} (project data was not deleted)");
    Ok(())
}

fn reload_if_running() {
    #[cfg(target_os = "linux")]
    if std::process::Command::new("systemctl")
        .args(["is-active", "--quiet", "bunbup.service"])
        .status()
        .is_ok_and(|s| s.success())
    {
        let _ = std::process::Command::new("systemctl")
            .args(["restart", "bunbup.service"])
            .status();
    }
}

pub async fn serve_registry(path: &Path, bind: Option<String>, port: Option<u16>) -> Result<()> {
    let registry = load_registry(path)?;
    if registry.indexes.is_empty() {
        bail!("registry contains no indexes");
    }
    let bind = bind.unwrap_or(registry.bind);
    let (listener, selected) =
        bind_listener(&bind, port.or(Some(registry.port)), registry.port).await?;
    let mut router = Router::new();
    for item in registry.indexes {
        let context = ProjectContext::new(item.project, None)?;
        let runtime = Runtime::open(context).await?;
        runtime.start_scanner();
        let prefix = format!("/{}", item.name);
        router = router.nest(
            &prefix,
            project_router(runtime, item.token, &prefix, &bind, selected),
        );
    }
    println!("BunBup central MCP listening on http://{bind}:{selected}/<index>/mcp");
    axum::serve(listener, router).await?;
    Ok(())
}

pub fn system_service(_action: &str) -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        let status = std::process::Command::new("systemctl")
            .args([_action, "bunbup.service"])
            .status()?;
        if !status.success() {
            bail!("systemctl {_action} bunbup.service failed");
        }
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        bail!("central system service management is currently supported on Linux")
    }
}
