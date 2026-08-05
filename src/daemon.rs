use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use fs2::FileExt;
use serde::{Deserialize, Serialize};

use crate::cli::ProgressMode;
use crate::config::ProjectContext;
use crate::database::now_ms;
use crate::progress::{CancellationToken, IndexState, read_state, write_json_atomic};

const START_TIMEOUT: Duration = Duration::from_secs(10);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonState {
    pub instance_id: String,
    pub state: String,
    pub pid: u32,
    pub project: String,
    pub data_dir: String,
    pub log_path: String,
    pub started_at_ms: u64,
    pub heartbeat_at_ms: u64,
    pub finished_at_ms: Option<u64>,
    pub message: Option<String>,
}

#[derive(Debug, Serialize)]
struct DaemonStatus {
    running: bool,
    daemon: Option<DaemonState>,
    index: Option<IndexState>,
}

struct RuntimePaths {
    data_dir: PathBuf,
    runtime_dir: PathBuf,
    lock: PathBuf,
    state: PathBuf,
    log: PathBuf,
}

impl RuntimePaths {
    fn resolve(context: &ProjectContext) -> Result<Self> {
        let config = context.load_config()?;
        let data_dir = context.data_dir(&config);
        let runtime_dir = data_dir.join("runtime");
        Ok(Self {
            lock: runtime_dir.join("daemon.lock"),
            state: runtime_dir.join("daemon.json"),
            log: data_dir.join("logs/daemon.log"),
            data_dir,
            runtime_dir,
        })
    }

    fn create_directories(&self) -> Result<()> {
        fs::create_dir_all(&self.runtime_dir)?;
        if let Some(parent) = self.log.parent() {
            fs::create_dir_all(parent)?;
        }
        Ok(())
    }
}

pub fn start(context: &ProjectContext) -> Result<()> {
    if !context.config_path().is_file() {
        bail!(
            "project is not initialized: {}; run `bunbup init` first",
            context.config_path().display()
        );
    }
    let paths = RuntimePaths::resolve(context)?;
    paths.create_directories()?;
    if lock_is_held(&paths.lock)? {
        let state = read_daemon_state(&paths.state)?;
        let identity = state
            .map(|value| format!("pid={} state={}", value.pid, value.state))
            .unwrap_or_else(|| "state unavailable".to_string());
        bail!("daemon is already running for this project ({identity})");
    }

    let instance_id = format!("{}-{}", now_ms(), std::process::id());
    let timestamp = now_ms();
    let state = DaemonState {
        instance_id: instance_id.clone(),
        state: "starting".to_string(),
        pid: 0,
        project: context.root.to_string_lossy().into_owned(),
        data_dir: paths.data_dir.to_string_lossy().into_owned(),
        log_path: paths.log.to_string_lossy().into_owned(),
        started_at_ms: timestamp,
        heartbeat_at_ms: timestamp,
        finished_at_ms: None,
        message: None,
    };
    write_json_atomic(&paths.state, &state)?;

    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&paths.log)
        .with_context(|| format!("cannot open {}", paths.log.display()))?;
    let stderr = log.try_clone()?;
    let executable = std::env::current_exe().context("cannot resolve current executable")?;
    let mut command = Command::new(executable);
    command
        .arg("--project")
        .arg(&context.root)
        .arg("--data-dir")
        .arg(&paths.data_dir)
        .arg("daemon")
        .arg("run")
        .arg("--instance-id")
        .arg(&instance_id)
        .current_dir(&context.root)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(stderr));
    let mut child = spawn_detached(&mut command)?;

    let deadline = Instant::now() + START_TIMEOUT;
    loop {
        if let Some(ready) = read_daemon_state(&paths.state)?
            && ready.instance_id == instance_id
            && ready.state == "running"
            && lock_is_held(&paths.lock)?
        {
            println!("daemon started: pid={}", ready.pid);
            println!("project: {}", context.root.display());
            println!("log: {}", paths.log.display());
            return Ok(());
        }
        if let Some(exit) = child.try_wait()? {
            bail!(
                "daemon exited before becoming ready ({exit}); log: {}{}",
                paths.log.display(),
                log_tail(&paths.log)?
            );
        }
        if Instant::now() >= deadline {
            let _ = send_signal(child.id(), false);
            bail!(
                "daemon did not become ready within {}s; log: {}",
                START_TIMEOUT.as_secs(),
                paths.log.display()
            );
        }
        thread::sleep(Duration::from_millis(100));
    }
}

pub async fn run(context: &ProjectContext, instance_id: String) -> Result<()> {
    if !context.config_path().is_file() {
        bail!("daemon requires an initialized project");
    }
    let paths = RuntimePaths::resolve(context)?;
    paths.create_directories()?;
    let mut lock_file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&paths.lock)
        .with_context(|| format!("cannot open {}", paths.lock.display()))?;
    lock_file
        .try_lock_exclusive()
        .map_err(|error| anyhow::Error::new(error).context("daemon lock is already held"))?;

    let timestamp = now_ms();
    let state = Arc::new(Mutex::new(DaemonState {
        instance_id,
        state: "running".to_string(),
        pid: std::process::id(),
        project: context.root.to_string_lossy().into_owned(),
        data_dir: paths.data_dir.to_string_lossy().into_owned(),
        log_path: paths.log.to_string_lossy().into_owned(),
        started_at_ms: timestamp,
        heartbeat_at_ms: timestamp,
        finished_at_ms: None,
        message: None,
    }));
    write_lock_metadata(&mut lock_file, &lock(&state))?;
    write_json_atomic(&paths.state, &*lock(&state))?;

    let cancellation = CancellationToken::default();
    let signal = cancellation.flag();
    ctrlc::set_handler(move || signal.store(true, Ordering::SeqCst))
        .context("cannot install daemon shutdown signal handler")?;

    let heartbeat_stop = Arc::new(AtomicBool::new(false));
    let heartbeat = spawn_heartbeat(
        Arc::clone(&state),
        paths.state.clone(),
        Arc::clone(&heartbeat_stop),
    );
    println!(
        "daemon running: pid={} project={}",
        std::process::id(),
        context.root.display()
    );
    let outcome = crate::commands::watch_with_shutdown(
        context,
        None,
        cancellation,
        ProgressMode::Auto,
        5,
        false,
    )
    .await;

    heartbeat_stop.store(true, Ordering::SeqCst);
    let _ = heartbeat.join();
    {
        let mut state = lock(&state);
        state.state = if outcome.is_ok() {
            "stopped".to_string()
        } else {
            "failed".to_string()
        };
        state.heartbeat_at_ms = now_ms();
        state.finished_at_ms = Some(state.heartbeat_at_ms);
        state.message = outcome.as_ref().err().map(|error| format!("{error:#}"));
        write_json_atomic(&paths.state, &*state)?;
    }
    fs2::FileExt::unlock(&lock_file)?;
    outcome
}

pub fn status(context: &ProjectContext, json: bool) -> Result<()> {
    let paths = RuntimePaths::resolve(context)?;
    let daemon = read_daemon_state(&paths.state)?;
    let running = lock_is_held(&paths.lock)?;
    let report = DaemonStatus {
        running,
        daemon,
        index: read_state(&paths.data_dir)?,
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    println!("running: {}", report.running);
    if let Some(state) = &report.daemon {
        println!("state: {}", state.state);
        println!("pid: {}", state.pid);
        println!("project: {}", state.project);
        println!("log: {}", state.log_path);
    }
    if let Some(index) = &report.index {
        println!(
            "index: {} {}/{} stage={} indexed={} unchanged={} failed={}",
            index.state,
            index.completed,
            index.total,
            index.stage,
            index.indexed,
            index.unchanged,
            index.failed
        );
    }
    Ok(())
}

pub fn stop(context: &ProjectContext, timeout_secs: u64, force: bool) -> Result<()> {
    let paths = RuntimePaths::resolve(context)?;
    if !lock_is_held(&paths.lock)? {
        println!("daemon is not running");
        return Ok(());
    }
    let state = read_daemon_state(&paths.state)?
        .with_context(|| format!("daemon is locked but {} is missing", paths.state.display()))?;
    if state.pid == 0 {
        bail!("daemon state does not contain a valid pid");
    }
    send_signal(state.pid, false)?;
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    while lock_is_held(&paths.lock)? {
        if Instant::now() >= deadline {
            if !force {
                bail!(
                    "daemon pid={} did not stop within {}s; retry with --force to send SIGKILL",
                    state.pid,
                    timeout_secs
                );
            }
            send_signal(state.pid, true)?;
            wait_for_unlock(&paths.lock, Duration::from_secs(5))?;
            println!("daemon killed: pid={}", state.pid);
            return Ok(());
        }
        thread::sleep(Duration::from_millis(100));
    }
    println!("daemon stopped: pid={}", state.pid);
    Ok(())
}

pub fn restart(context: &ProjectContext, timeout_secs: u64, force: bool) -> Result<()> {
    stop(context, timeout_secs, force)?;
    start(context)
}

pub fn process_is_running(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    process_is_running_platform(pid)
}

fn spawn_heartbeat(
    state: Arc<Mutex<DaemonState>>,
    state_path: PathBuf,
    stopped: Arc<AtomicBool>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        while !stopped.load(Ordering::SeqCst) {
            {
                let mut state = lock(&state);
                state.heartbeat_at_ms = now_ms();
                let _ = write_json_atomic(&state_path, &*state);
            }
            thread::sleep(HEARTBEAT_INTERVAL);
        }
    })
}

fn read_daemon_state(path: &Path) -> Result<Option<DaemonState>> {
    if !path.exists() {
        return Ok(None);
    }
    let content =
        fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    let state =
        serde_json::from_str(&content).with_context(|| format!("invalid {}", path.display()))?;
    Ok(Some(state))
}

fn write_lock_metadata(file: &mut File, state: &DaemonState) -> Result<()> {
    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    serde_json::to_writer_pretty(&mut *file, state)?;
    file.write_all(b"\n")?;
    file.sync_data()?;
    Ok(())
}

fn lock_is_held(path: &Path) -> Result<bool> {
    if !path.exists() {
        return Ok(false);
    }
    let file = OpenOptions::new().read(true).write(true).open(path)?;
    match file.try_lock_exclusive() {
        Ok(()) => {
            fs2::FileExt::unlock(&file)?;
            Ok(false)
        }
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Ok(true),
        Err(error) => Err(error).with_context(|| format!("cannot inspect {}", path.display())),
    }
}

fn wait_for_unlock(path: &Path, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    while lock_is_held(path)? {
        if Instant::now() >= deadline {
            bail!("daemon lock remained held after forced termination");
        }
        thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

fn log_tail(path: &Path) -> Result<String> {
    let mut content = String::new();
    File::open(path)?.read_to_string(&mut content)?;
    let lines = content.lines().rev().take(8).collect::<Vec<_>>();
    if lines.is_empty() {
        return Ok(String::new());
    }
    Ok(format!(
        "\n{}",
        lines.into_iter().rev().collect::<Vec<_>>().join("\n")
    ))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(unix)]
fn spawn_detached(command: &mut Command) -> Result<Child> {
    use std::os::unix::process::CommandExt;

    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    command.spawn().context("cannot start detached daemon")
}

#[cfg(not(unix))]
fn spawn_detached(_command: &mut Command) -> Result<Child> {
    bail!("project daemon mode is currently supported on macOS and Linux")
}

#[cfg(unix)]
fn send_signal(pid: u32, force: bool) -> Result<()> {
    let pid = i32::try_from(pid).context("daemon pid is out of range")?;
    let signal = if force { libc::SIGKILL } else { libc::SIGTERM };
    let result = unsafe { libc::kill(pid, signal) };
    if result == 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) {
        return Ok(());
    }
    Err(error).context("cannot signal daemon")
}

#[cfg(not(unix))]
fn send_signal(_pid: u32, _force: bool) -> Result<()> {
    bail!("project daemon mode is currently supported on macOS and Linux")
}

#[cfg(unix)]
fn process_is_running_platform(pid: u32) -> bool {
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    let result = unsafe { libc::kill(pid, 0) };
    if result == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(not(unix))]
fn process_is_running_platform(pid: u32) -> bool {
    pid == std::process::id()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn held_lock_is_detected_and_released() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("daemon.lock");
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)?;
        file.try_lock_exclusive()?;
        assert!(lock_is_held(&path)?);
        fs2::FileExt::unlock(&file)?;
        assert!(!lock_is_held(&path)?);
        Ok(())
    }
}
