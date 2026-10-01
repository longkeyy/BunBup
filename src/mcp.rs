use std::{
    collections::HashMap,
    convert::Infallible,
    fs,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex as StdMutex, Weak},
    task::{Context as TaskContext, Poll},
    time::{Duration, Instant},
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
        Transport, stdio,
        streamable_http_server::{
            StreamableHttpServerConfig, StreamableHttpService,
            session::{ServerSseMessage, SessionId, SessionManager, local::LocalSessionManager},
        },
    },
};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore, oneshot};

use crate::{
    cli::SearchMode, commands, config::ProjectContext, database::Database, indexer, search,
};

#[derive(Clone)]
struct Runtime {
    context: ProjectContext,
    database: Database,
    scan_lock: Arc<Mutex<()>>,
    _project_lock: Arc<fs::File>,
    session_idle_ttl_secs: u64,
    max_sessions: usize,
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
        let database = Database::open_or_create_active_with_cache(
            &context.data_dir(&config),
            config.storage.lock_timeout_secs,
            config.storage.engine,
            config.storage.block_cache_mb,
        )
        .await?;
        Ok(Self {
            context,
            database,
            scan_lock: Arc::new(Mutex::new(())),
            _project_lock: Arc::new(project_lock),
            session_idle_ttl_secs: config.services.session_idle_ttl_secs,
            max_sessions: config.services.max_sessions,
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

const SESSION_QUEUE_CAPACITY: usize = 16;

struct SseSession {
    sender: mpsc::Sender<ClientJsonRpcMessage>,
    last_activity: Instant,
    cancel: Option<oneshot::Sender<()>>,
    _permit: OwnedSemaphorePermit,
}

impl Drop for SseSession {
    fn drop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(());
        }
    }
}

type Sessions = Arc<StdMutex<HashMap<String, SseSession>>>;

struct SessionGuard {
    sessions: Weak<StdMutex<HashMap<String, SseSession>>>,
    id: String,
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        if let Some(sessions) = self.sessions.upgrade() {
            sessions.lock().unwrap().remove(&self.id);
        }
    }
}

// Axum drops this stream when the HTTP connection closes, even if no more
// messages arrive. The guard removes the sender and cancels the MCP service.
struct SessionStream<S> {
    inner: Pin<Box<S>>,
    _guard: SessionGuard,
}

impl<S: futures::Stream> futures::Stream for SessionStream<S> {
    type Item = S::Item;
    fn poll_next(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
        self.get_mut().inner.as_mut().poll_next(cx)
    }
}

#[derive(Clone)]
struct SseState {
    server: BunBupMcp,
    sessions: Sessions,
    permits: Arc<Semaphore>,
    idle_ttl: Duration,
    token: String,
    base: String,
}

fn expire_sse_sessions(sessions: &Sessions, idle_ttl: Duration) {
    sessions.lock().unwrap().retain(|_, session| {
        session.last_activity.elapsed() < idle_ttl && !session.sender.is_closed()
    });
}

fn start_sse_cleanup(sessions: &Sessions, idle_ttl: Duration) {
    let sessions = Arc::downgrade(sessions);
    tokio::spawn(async move {
        let interval = idle_ttl.min(Duration::from_secs(30));
        loop {
            tokio::time::sleep(interval).await;
            let Some(sessions) = sessions.upgrade() else {
                break;
            };
            expire_sse_sessions(&sessions, idle_ttl);
        }
    });
}

async fn sse_open(
    State(state): State<SseState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !state.token.is_empty() && query.get("token") != Some(&state.token) {
        return (StatusCode::UNAUTHORIZED, "invalid token").into_response();
    }
    expire_sse_sessions(&state.sessions, state.idle_ttl);
    let Ok(permit) = state.permits.clone().try_acquire_owned() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "session limit reached").into_response();
    };
    let id = uuid::Uuid::new_v4().to_string();
    let (client_tx, client_rx) = mpsc::channel::<ClientJsonRpcMessage>(SESSION_QUEUE_CAPACITY);
    let (server_tx, server_rx) = mpsc::channel::<ServerJsonRpcMessage>(SESSION_QUEUE_CAPACITY);
    let (cancel_tx, mut cancel_rx) = oneshot::channel();
    state.sessions.lock().unwrap().insert(
        id.clone(),
        SseSession {
            sender: client_tx,
            last_activity: Instant::now(),
            cancel: Some(cancel_tx),
            _permit: permit,
        },
    );
    let server = state.server.clone();
    let task_guard = SessionGuard {
        sessions: Arc::downgrade(&state.sessions),
        id: id.clone(),
    };
    tokio::spawn(async move {
        let _guard = task_guard;
        let service = tokio::select! {
            result = server.serve((server_tx, client_rx)) => result,
            _ = &mut cancel_rx => return,
        };
        if let Ok(service) = service {
            let cancellation = service.cancellation_token();
            tokio::select! {
                _ = service.waiting() => {},
                _ = &mut cancel_rx => cancellation.cancel(),
            }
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
    Sse::new(SessionStream {
        inner: Box::pin(first.chain(messages)),
        _guard: SessionGuard {
            sessions: Arc::downgrade(&state.sessions),
            id,
        },
    })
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
    let mut sessions = state.sessions.lock().unwrap();
    let expired = sessions
        .get(id)
        .is_some_and(|session| session.last_activity.elapsed() >= state.idle_ttl);
    if expired {
        sessions.remove(id);
        return (StatusCode::GONE, "session expired").into_response();
    }
    let Some(session) = sessions.get_mut(id) else {
        return (StatusCode::NOT_FOUND, "unknown session").into_response();
    };
    // Keep one sender per session: futures channels grant each cloned sender
    // an extra slot, which would undermine the bound under concurrent POSTs.
    match session.sender.try_send(message) {
        Ok(()) => {
            session.last_activity = Instant::now();
            StatusCode::ACCEPTED.into_response()
        }
        Err(error) if error.is_full() => {
            (StatusCode::TOO_MANY_REQUESTS, "session queue full").into_response()
        }
        Err(_) => {
            sessions.remove(id);
            (StatusCode::GONE, "session closed").into_response()
        }
    }
}

struct HttpSession {
    last_activity: Instant,
    closing: bool,
    _permit: OwnedSemaphorePermit,
}

type LocalTransport = <LocalSessionManager as SessionManager>::Transport;

struct SessionTransport {
    inner: LocalTransport,
    entries: Weak<StdMutex<HashMap<SessionId, HttpSession>>>,
    local: Weak<LocalSessionManager>,
    id: SessionId,
}

impl Drop for SessionTransport {
    fn drop(&mut self) {
        let entry = self
            .entries
            .upgrade()
            .and_then(|entries| entries.lock().unwrap().remove(&self.id));
        if let Some(local) = self.local.upgrade() {
            if let Ok(mut sessions) = local.sessions.try_write() {
                sessions.remove(&self.id);
            } else if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                let id = self.id.clone();
                let local = local.clone();
                // Hold the permit until the local table has actually released
                // its handle, even if another request is holding its lock.
                runtime.spawn(async move {
                    local.sessions.write().await.remove(&id);
                    drop(entry);
                });
                return;
            }
        }
        drop(entry);
    }
}

impl Transport<rmcp::RoleServer> for SessionTransport {
    type Error = <LocalTransport as Transport<rmcp::RoleServer>>::Error;

    fn send(
        &mut self,
        message: ServerJsonRpcMessage,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        self.inner.send(message)
    }

    async fn receive(&mut self) -> Option<ClientJsonRpcMessage> {
        self.inner.receive().await
    }

    async fn close(&mut self) -> Result<(), Self::Error> {
        self.inner.close().await
    }
}

struct BoundedSessionManager {
    local: Arc<LocalSessionManager>,
    entries: Arc<StdMutex<HashMap<SessionId, HttpSession>>>,
    permits: Arc<Semaphore>,
    idle_ttl: Duration,
}

impl BoundedSessionManager {
    async fn require_active(&self, id: &SessionId) -> std::io::Result<()> {
        if self.has_session(id).await? {
            Ok(())
        } else {
            Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "session expired or unknown",
            ))
        }
    }

    async fn expire_idle(&self) {
        let expired = {
            let mut entries = self.entries.lock().unwrap();
            entries
                .iter_mut()
                .filter_map(|(id, entry)| {
                    if entry.closing || entry.last_activity.elapsed() >= self.idle_ttl {
                        entry.closing = true;
                        Some(id.clone())
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>()
        };
        // Close workers concurrently so an unresponsive worker cannot delay
        // cleanup of all other expired sessions by a full timeout each.
        futures::future::join_all(expired.into_iter().map(|id| async move {
            let _ = tokio::time::timeout(Duration::from_secs(5), self.close_session(&id)).await;
        }))
        .await;
    }
}

fn start_http_cleanup(manager: &Arc<BoundedSessionManager>) {
    let manager = Arc::downgrade(manager);
    tokio::spawn(async move {
        loop {
            let Some(current) = manager.upgrade() else {
                break;
            };
            let interval = current.idle_ttl.min(Duration::from_secs(30));
            drop(current);
            tokio::time::sleep(interval).await;
            let Some(current) = manager.upgrade() else {
                break;
            };
            current.expire_idle().await;
        }
    });
}

impl SessionManager for BoundedSessionManager {
    type Error = std::io::Error;
    type Transport = SessionTransport;

    async fn create_session(&self) -> std::io::Result<(SessionId, Self::Transport)> {
        let permit = self.permits.clone().try_acquire_owned().map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::WouldBlock, "session limit reached")
        })?;
        let (id, transport) = self
            .local
            .create_session()
            .await
            .map_err(std::io::Error::other)?;
        self.entries.lock().unwrap().insert(
            id.clone(),
            HttpSession {
                last_activity: Instant::now(),
                closing: false,
                _permit: permit,
            },
        );
        let transport = SessionTransport {
            inner: transport,
            entries: Arc::downgrade(&self.entries),
            local: Arc::downgrade(&self.local),
            id: id.clone(),
        };
        Ok((id, transport))
    }

    async fn initialize_session(
        &self,
        id: &SessionId,
        message: ClientJsonRpcMessage,
    ) -> std::io::Result<ServerJsonRpcMessage> {
        self.require_active(id).await?;
        match self.local.initialize_session(id, message).await {
            Ok(message) => Ok(message),
            Err(error) => {
                let _ = self.close_session(id).await;
                Err(std::io::Error::other(error))
            }
        }
    }

    async fn has_session(&self, id: &SessionId) -> std::io::Result<bool> {
        let active = {
            let mut entries = self.entries.lock().unwrap();
            match entries.get_mut(id) {
                Some(entry) if !entry.closing && entry.last_activity.elapsed() < self.idle_ttl => {
                    entry.last_activity = Instant::now();
                    true
                }
                _ => false,
            }
        };
        if !active {
            let _ = tokio::time::timeout(Duration::from_secs(5), self.close_session(id)).await;
        }
        Ok(active)
    }

    async fn close_session(&self, id: &SessionId) -> std::io::Result<()> {
        if let Some(entry) = self.entries.lock().unwrap().get_mut(id) {
            entry.closing = true;
        }
        self.local
            .close_session(id)
            .await
            .map_err(std::io::Error::other)?;
        self.entries.lock().unwrap().remove(id);
        Ok(())
    }

    async fn create_stream(
        &self,
        id: &SessionId,
        message: ClientJsonRpcMessage,
    ) -> std::io::Result<impl futures::Stream<Item = ServerSseMessage> + Send + Sync + 'static>
    {
        self.require_active(id).await?;
        self.local
            .create_stream(id, message)
            .await
            .map_err(std::io::Error::other)
    }

    async fn accept_message(
        &self,
        id: &SessionId,
        message: ClientJsonRpcMessage,
    ) -> std::io::Result<()> {
        self.require_active(id).await?;
        self.local
            .accept_message(id, message)
            .await
            .map_err(std::io::Error::other)
    }

    async fn create_standalone_stream(
        &self,
        id: &SessionId,
    ) -> std::io::Result<impl futures::Stream<Item = ServerSseMessage> + Send + Sync + 'static>
    {
        self.require_active(id).await?;
        self.local
            .create_standalone_stream(id)
            .await
            .map_err(std::io::Error::other)
    }

    async fn resume(
        &self,
        id: &SessionId,
        last_event_id: String,
    ) -> std::io::Result<impl futures::Stream<Item = ServerSseMessage> + Send + Sync + 'static>
    {
        self.require_active(id).await?;
        self.local
            .resume(id, last_event_id)
            .await
            .map_err(std::io::Error::other)
    }
}

fn project_router(runtime: Runtime, token: String, prefix: &str, bind: &str, port: u16) -> Router {
    let idle_ttl = Duration::from_secs(runtime.session_idle_ttl_secs.max(1));
    let permits = Arc::new(Semaphore::new(runtime.max_sessions.max(1)));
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
    let mut manager = LocalSessionManager::default();
    manager.session_config.keep_alive = Some(idle_ttl);
    manager.session_config.channel_capacity = SESSION_QUEUE_CAPACITY;
    let manager = Arc::new(manager);
    let manager = Arc::new(BoundedSessionManager {
        local: manager,
        entries: Arc::new(StdMutex::new(HashMap::new())),
        permits: permits.clone(),
        idle_ttl,
    });
    start_http_cleanup(&manager);
    let stream = StreamableHttpService::new(
        {
            let server = server.clone();
            move || Ok(server.clone())
        },
        manager,
        http_config,
    );
    let auth = Auth(token.clone());
    let mcp = Router::new()
        .nest_service("/mcp", stream)
        .layer(middleware::from_fn_with_state(auth, authorize));
    let sessions = Arc::new(StdMutex::new(HashMap::new()));
    start_sse_cleanup(&sessions, idle_ttl);
    let sse_state = SseState {
        server,
        sessions,
        permits,
        idle_ttl,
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

#[cfg(test)]
mod session_tests {
    use super::*;

    fn message() -> ClientJsonRpcMessage {
        serde_json::from_value(serde_json::json!({
            "jsonrpc": "2.0", "method": "notifications/initialized"
        }))
        .unwrap()
    }

    fn add_sse_session(
        sessions: &Sessions,
        permits: &Arc<Semaphore>,
        id: &str,
    ) -> (mpsc::Receiver<ClientJsonRpcMessage>, oneshot::Receiver<()>) {
        let (sender, receiver) = mpsc::channel(SESSION_QUEUE_CAPACITY);
        let (cancel, cancelled) = oneshot::channel();
        sessions.lock().unwrap().insert(
            id.into(),
            SseSession {
                sender,
                last_activity: Instant::now(),
                cancel: Some(cancel),
                _permit: permits.clone().try_acquire_owned().unwrap(),
            },
        );
        (receiver, cancelled)
    }

    #[tokio::test]
    async fn dropping_sse_body_releases_session_and_cancels_service() {
        let sessions = Arc::new(StdMutex::new(HashMap::new()));
        let permits = Arc::new(Semaphore::new(1));
        let (_receiver, cancelled) = add_sse_session(&sessions, &permits, "connection");
        let stream = SessionStream {
            inner: Box::pin(futures::stream::pending::<()>()),
            _guard: SessionGuard {
                sessions: Arc::downgrade(&sessions),
                id: "connection".into(),
            },
        };
        assert_eq!(permits.available_permits(), 0);
        drop(stream);
        assert!(sessions.lock().unwrap().is_empty());
        assert_eq!(permits.available_permits(), 1);
        assert!(cancelled.await.is_ok());
    }

    #[tokio::test]
    async fn sse_expiry_preserves_active_session_and_reclaims_dead_receiver() {
        let sessions = Arc::new(StdMutex::new(HashMap::new()));
        let permits = Arc::new(Semaphore::new(3));
        let (_idle_receiver, expired) = add_sse_session(&sessions, &permits, "idle");
        let (_active_receiver, mut active) = add_sse_session(&sessions, &permits, "active");
        let (closed_receiver, closed) = add_sse_session(&sessions, &permits, "closed");
        sessions
            .lock()
            .unwrap()
            .get_mut("idle")
            .unwrap()
            .last_activity = Instant::now() - Duration::from_secs(60);
        drop(closed_receiver);
        expire_sse_sessions(&sessions, Duration::from_secs(30));
        assert!(expired.await.is_ok());
        assert!(closed.await.is_ok());
        assert!(active.try_recv().is_err());
        assert!(sessions.lock().unwrap().contains_key("active"));
        assert_eq!(sessions.lock().unwrap().len(), 1);
        assert_eq!(permits.available_permits(), 2);
    }

    #[tokio::test]
    async fn sse_queue_does_not_grow_when_client_outpaces_service() {
        let sessions = Arc::new(StdMutex::new(HashMap::new()));
        let permits = Arc::new(Semaphore::new(1));
        let (_receiver, _cancelled) = add_sse_session(&sessions, &permits, "slow");
        let mut table = sessions.lock().unwrap();
        let sender = &mut table.get_mut("slow").unwrap().sender;
        let mut accepted = 0;
        for _ in 0..1000 {
            match sender.try_send(message()) {
                Ok(()) => accepted += 1,
                Err(error) => assert!(error.is_full()),
            }
        }
        // futures::mpsc grants one reserved slot to its single sender.
        assert_eq!(accepted, SESSION_QUEUE_CAPACITY + 1);
    }

    fn http_manager(max_sessions: usize) -> Arc<BoundedSessionManager> {
        Arc::new(BoundedSessionManager {
            local: Arc::new(LocalSessionManager::default()),
            entries: Arc::new(StdMutex::new(HashMap::new())),
            permits: Arc::new(Semaphore::new(max_sessions)),
            idle_ttl: Duration::from_secs(30),
        })
    }

    #[tokio::test]
    async fn concurrent_http_admission_obeys_limit_and_delete_releases_slot() {
        let manager = http_manager(4);
        let results = futures::future::join_all((0..32).map(|_| {
            let manager = manager.clone();
            async move { manager.create_session().await }
        }))
        .await;
        let admitted: Vec<_> = results.into_iter().filter_map(Result::ok).collect();
        assert_eq!(admitted.len(), 4);
        assert_eq!(manager.local.sessions.read().await.len(), 4);
        manager.close_session(&admitted[0].0).await.unwrap();
        assert!(manager.create_session().await.is_ok());
    }

    #[tokio::test]
    async fn timed_out_http_close_retains_capacity_until_handle_is_removed() {
        let manager = http_manager(1);
        let (id, _transport) = manager.create_session().await.unwrap();
        let locked = manager.local.sessions.read().await;
        assert!(
            tokio::time::timeout(Duration::from_millis(10), manager.close_session(&id))
                .await
                .is_err()
        );
        assert_eq!(manager.permits.available_permits(), 0);
        assert!(manager.entries.lock().unwrap().contains_key(&id));
        assert!(manager.create_session().await.is_err());
        drop(locked);
        manager.close_session(&id).await.unwrap();
        assert_eq!(manager.permits.available_permits(), 1);
    }

    #[tokio::test]
    async fn transport_drop_holds_capacity_while_local_table_is_locked() {
        let manager = http_manager(1);
        let (_id, transport) = manager.create_session().await.unwrap();
        let locked = manager.local.sessions.read().await;
        drop(transport);
        assert_eq!(manager.permits.available_permits(), 0);
        assert!(manager.create_session().await.is_err());
        drop(locked);
        let _permit = tokio::time::timeout(Duration::from_secs(1), manager.permits.acquire())
            .await
            .unwrap()
            .unwrap();
        assert!(manager.local.sessions.read().await.is_empty());
    }

    #[tokio::test]
    async fn terminated_http_transport_reclaims_session_without_waiting_for_ttl() {
        let manager = http_manager(1);
        let (id, transport) = manager.create_session().await.unwrap();
        drop(transport);
        assert!(manager.entries.lock().unwrap().is_empty());
        assert!(!manager.local.sessions.read().await.contains_key(&id));
        assert_eq!(manager.permits.available_permits(), 1);
    }

    #[tokio::test]
    async fn http_ttl_removes_local_handle_and_releases_slot() {
        let manager = http_manager(1);
        let (id, _transport) = manager.create_session().await.unwrap();
        manager
            .entries
            .lock()
            .unwrap()
            .get_mut(&id)
            .unwrap()
            .last_activity = Instant::now() - Duration::from_secs(60);
        assert!(!manager.has_session(&id).await.unwrap());
        assert!(!manager.local.sessions.read().await.contains_key(&id));
        assert!(manager.entries.lock().unwrap().is_empty());
        assert!(manager.create_session().await.is_ok());
    }

    #[tokio::test]
    async fn http_background_expiry_reclaims_abandoned_initialization() {
        let manager = http_manager(1);
        let (id, _transport) = manager.create_session().await.unwrap();
        manager
            .entries
            .lock()
            .unwrap()
            .get_mut(&id)
            .unwrap()
            .last_activity = Instant::now() - Duration::from_secs(60);
        manager.expire_idle().await;
        assert!(manager.local.sessions.read().await.is_empty());
        assert_eq!(manager.permits.available_permits(), 1);
    }
}
