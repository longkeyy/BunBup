use std::fs;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::cli::ProgressMode;
use crate::database::now_ms;

const STATE_FILE: &str = "index-state.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexState {
    pub state: String,
    pub pid: u32,
    pub stage: String,
    pub discovered: usize,
    pub total: usize,
    pub completed: usize,
    pub indexed: usize,
    pub unchanged: usize,
    pub removed: usize,
    pub failed: usize,
    pub in_flight: usize,
    pub extraction_workers: usize,
    pub queue_capacity: usize,
    pub chunks: usize,
    pub current_file: Option<String>,
    pub generation: Option<String>,
    pub started_at_ms: u64,
    pub heartbeat_at_ms: u64,
    pub finished_at_ms: Option<u64>,
    pub message: Option<String>,
}

impl IndexState {
    pub fn is_running(&self) -> bool {
        self.state == "running"
    }
}

#[derive(Clone, Default)]
pub struct CancellationToken {
    cancelled: Arc<AtomicBool>,
}

impl CancellationToken {
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub fn flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancelled)
    }

    pub fn from_flag(flag: Arc<AtomicBool>) -> Self {
        Self { cancelled: flag }
    }
}

#[derive(Clone)]
pub struct ProgressTracker {
    state: Arc<Mutex<IndexState>>,
}

impl ProgressTracker {
    pub fn set_stage(&self, stage: &str) {
        self.update(|state| state.stage = stage.to_string());
    }

    pub fn set_generation(&self, generation: &str) {
        self.update(|state| state.generation = Some(generation.to_string()));
    }

    pub fn discovered(&self) {
        self.update(|state| state.discovered += 1);
    }

    pub fn set_total(&self, total: usize) {
        self.update(|state| state.total = total);
    }

    pub fn extraction_started(&self, path: &Path) {
        self.update(|state| {
            state.stage = "extract".to_string();
            state.in_flight += 1;
            state.current_file = Some(path.to_string_lossy().into_owned());
        });
    }

    pub fn embedding(&self, path: &Path, chunks: usize) {
        self.update(|state| {
            state.stage = "embedding".to_string();
            state.current_file = Some(path.to_string_lossy().into_owned());
            state.chunks += chunks;
        });
    }

    pub fn database(&self, path: &Path) {
        self.update(|state| {
            state.stage = "database".to_string();
            state.current_file = Some(path.to_string_lossy().into_owned());
        });
    }

    pub fn indexed(&self) {
        self.update(|state| {
            state.indexed += 1;
            state.completed += 1;
            state.in_flight = state.in_flight.saturating_sub(1);
        });
    }

    pub fn unchanged(&self) {
        self.unchanged_by(1);
    }

    pub fn unchanged_by(&self, count: usize) {
        self.update(|state| {
            state.unchanged += count;
            state.completed += count;
        });
    }

    pub fn failed(&self, active: bool) {
        self.update(|state| {
            state.failed += 1;
            state.completed += 1;
            if active {
                state.in_flight = state.in_flight.saturating_sub(1);
            }
        });
    }

    pub fn discovery_failed(&self) {
        self.update(|state| state.failed += 1);
    }

    pub fn removed(&self) {
        self.update(|state| state.removed += 1);
    }

    pub fn snapshot(&self) -> IndexState {
        lock(&self.state).clone()
    }

    fn heartbeat(&self) {
        lock(&self.state).heartbeat_at_ms = now_ms();
    }

    fn update(&self, action: impl FnOnce(&mut IndexState)) {
        let mut state = lock(&self.state);
        action(&mut state);
        state.heartbeat_at_ms = now_ms();
    }
}

pub struct ProgressSession {
    tracker: ProgressTracker,
    state_path: PathBuf,
    stopped: Arc<AtomicBool>,
    reporter: Option<JoinHandle<()>>,
    rendered_dynamic_line: bool,
    finished: bool,
}

impl ProgressSession {
    pub fn start(
        data_dir: &Path,
        mode: ProgressMode,
        heartbeat_secs: u64,
        extraction_workers: usize,
        queue_capacity: usize,
    ) -> Result<Self> {
        if heartbeat_secs == 0 {
            bail!("progress interval must be greater than zero");
        }
        fs::create_dir_all(data_dir)?;
        let timestamp = now_ms();
        let state = IndexState {
            state: "running".to_string(),
            pid: std::process::id(),
            stage: "discover".to_string(),
            discovered: 0,
            total: 0,
            completed: 0,
            indexed: 0,
            unchanged: 0,
            removed: 0,
            failed: 0,
            in_flight: 0,
            extraction_workers,
            queue_capacity,
            chunks: 0,
            current_file: None,
            generation: None,
            started_at_ms: timestamp,
            heartbeat_at_ms: timestamp,
            finished_at_ms: None,
            message: None,
        };
        let state_path = data_dir.join(STATE_FILE);
        write_json_atomic(&state_path, &state)?;
        let tracker = ProgressTracker {
            state: Arc::new(Mutex::new(state)),
        };
        let stopped = Arc::new(AtomicBool::new(false));
        let output = resolve_output(mode);
        let rendered_dynamic_line = matches!(output, OutputMode::Dynamic);
        let reporter = spawn_reporter(
            tracker.clone(),
            state_path.clone(),
            Arc::clone(&stopped),
            output,
            heartbeat_secs,
        );
        Ok(Self {
            tracker,
            state_path,
            stopped,
            reporter: Some(reporter),
            rendered_dynamic_line,
            finished: false,
        })
    }

    pub fn tracker(&self) -> ProgressTracker {
        self.tracker.clone()
    }

    pub fn finish(mut self, state_name: &str, message: Option<String>) -> Result<IndexState> {
        {
            let mut state = lock(&self.tracker.state);
            state.state = state_name.to_string();
            state.stage = "finalize".to_string();
            state.heartbeat_at_ms = now_ms();
            state.finished_at_ms = Some(state.heartbeat_at_ms);
            state.message = message;
            state.in_flight = 0;
            state.current_file = None;
        }
        self.stopped.store(true, Ordering::SeqCst);
        if let Some(reporter) = self.reporter.take() {
            let _ = reporter.join();
        }
        let snapshot = self.tracker.snapshot();
        write_json_atomic(&self.state_path, &snapshot)?;
        if self.rendered_dynamic_line {
            eprintln!();
        }
        self.finished = true;
        Ok(snapshot)
    }
}

impl Drop for ProgressSession {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        {
            let mut state = lock(&self.tracker.state);
            state.state = "failed".to_string();
            state.stage = "finalize".to_string();
            state.finished_at_ms = Some(now_ms());
            state.heartbeat_at_ms = state.finished_at_ms.unwrap_or_default();
            state.message = Some("indexing terminated before completion".to_string());
        }
        self.stopped.store(true, Ordering::SeqCst);
        if let Some(reporter) = self.reporter.take() {
            let _ = reporter.join();
        }
        let _ = write_json_atomic(&self.state_path, &self.tracker.snapshot());
        if self.rendered_dynamic_line {
            eprintln!();
        }
    }
}

#[derive(Clone, Copy)]
enum OutputMode {
    Dynamic,
    Log,
    Json,
    Silent,
}

fn resolve_output(mode: ProgressMode) -> OutputMode {
    match mode {
        ProgressMode::Auto if std::io::stderr().is_terminal() => OutputMode::Dynamic,
        ProgressMode::Auto => OutputMode::Log,
        ProgressMode::Always => OutputMode::Dynamic,
        ProgressMode::Never => OutputMode::Silent,
        ProgressMode::Json => OutputMode::Json,
    }
}

fn spawn_reporter(
    tracker: ProgressTracker,
    state_path: PathBuf,
    stopped: Arc<AtomicBool>,
    output: OutputMode,
    heartbeat_secs: u64,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let refresh = Duration::from_millis(200);
        let mut last_persisted = Instant::now()
            .checked_sub(Duration::from_secs(heartbeat_secs))
            .unwrap_or_else(Instant::now);
        let mut first = true;
        while !stopped.load(Ordering::SeqCst) {
            if first || last_persisted.elapsed() >= Duration::from_secs(heartbeat_secs) {
                tracker.heartbeat();
                let snapshot = tracker.snapshot();
                let _ = write_json_atomic(&state_path, &snapshot);
                emit(output, &snapshot);
                last_persisted = Instant::now();
                first = false;
            } else if matches!(output, OutputMode::Dynamic) {
                let snapshot = tracker.snapshot();
                emit(output, &snapshot);
            }
            thread::sleep(refresh);
        }
        let snapshot = tracker.snapshot();
        let _ = write_json_atomic(&state_path, &snapshot);
        emit(output, &snapshot);
    })
}

fn emit(mode: OutputMode, state: &IndexState) {
    match mode {
        OutputMode::Dynamic => {
            eprint!("\r\x1b[2K{}", render_line(state));
            let _ = std::io::stderr().flush();
        }
        OutputMode::Log => eprintln!("index-progress {}", render_line(state)),
        OutputMode::Json => {
            if let Ok(json) = serde_json::to_string(state) {
                eprintln!("{json}");
            }
        }
        OutputMode::Silent => {}
    }
}

fn render_line(state: &IndexState) -> String {
    let percent = state
        .completed
        .saturating_mul(100)
        .checked_div(state.total)
        .unwrap_or(0);
    let elapsed = Duration::from_millis(now_ms().saturating_sub(state.started_at_ms));
    let eta = if state.completed > 0 && state.total > state.completed {
        let elapsed_ms = elapsed.as_millis() as u64;
        let remaining = state.total - state.completed;
        Some(Duration::from_millis(
            elapsed_ms.saturating_mul(remaining as u64) / state.completed as u64,
        ))
    } else {
        None
    };
    format!(
        "{} {}/{} {}% | indexed={} unchanged={} failed={} in-flight={} | stage={} chunks={} elapsed={} ETA={}",
        state.state,
        state.completed,
        state.total,
        percent,
        state.indexed,
        state.unchanged,
        state.failed,
        state.in_flight,
        state.stage,
        state.chunks,
        format_duration(elapsed),
        eta.map(format_duration)
            .unwrap_or_else(|| "--:--".to_string())
    )
}

fn format_duration(duration: Duration) -> String {
    let seconds = duration.as_secs();
    format!("{:02}:{:02}", seconds / 60, seconds % 60)
}

pub fn state_path(data_dir: &Path) -> PathBuf {
    data_dir.join(STATE_FILE)
}

pub fn read_state(data_dir: &Path) -> Result<Option<IndexState>> {
    let path = state_path(data_dir);
    if !path.exists() {
        return Ok(None);
    }
    let content =
        fs::read_to_string(&path).with_context(|| format!("cannot read {}", path.display()))?;
    let state =
        serde_json::from_str(&content).with_context(|| format!("invalid {}", path.display()))?;
    Ok(Some(state))
}

pub fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let parent = path
        .parent()
        .with_context(|| format!("path has no parent: {}", path.display()))?;
    fs::create_dir_all(parent)?;
    let temporary = parent.join(format!(
        ".{}.{}.tmp",
        path.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id()
    ));
    let bytes = serde_json::to_vec_pretty(value)?;
    fs::write(&temporary, bytes)
        .with_context(|| format!("cannot write {}", temporary.display()))?;
    fs::rename(&temporary, path).with_context(|| format!("cannot replace {}", path.display()))?;
    Ok(())
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_persists_final_state() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let session = ProgressSession::start(directory.path(), ProgressMode::Never, 1, 2, 3)?;
        let tracker = session.tracker();
        tracker.discovered();
        tracker.set_total(1);
        tracker.unchanged();
        session.finish("completed", None)?;
        let state = read_state(directory.path())?.expect("state file");
        assert_eq!(state.state, "completed");
        assert_eq!(state.completed, 1);
        assert_eq!(state.unchanged, 1);
        Ok(())
    }
}
