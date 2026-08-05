use std::fs;
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
use std::process::{Command, Output};

use anyhow::{Result, bail};

#[test]
fn full_and_scoped_incremental_search() -> Result<()> {
    let project = tempfile::tempdir()?;
    let architecture = project.path().join("raw/architecture");
    let manual = project.path().join("raw/manual");
    fs::create_dir_all(&architecture)?;
    fs::create_dir_all(&manual)?;
    fs::write(
        architecture.join("surreal-vector-search.md"),
        "SurrealDB stores full-text terms and HNSW vector embeddings.",
    )?;
    fs::write(
        manual.join("filename-first.txt"),
        "Filename matching is the primary retrieval lane.",
    )?;

    run(
        project.path(),
        &["--data-dir", "state", "init", "--no-vector"],
    )?;
    let config_path = project.path().join(".bunbup/config.toml");
    let config = fs::read_to_string(&config_path)?;
    assert!(config.contains("data_dir = \"state\""));
    assert!(config.contains("fulltext = true"));
    assert!(config.contains("vector = false"));
    assert!(config.contains("semantic_enabled = false"));
    let mut parsed: toml::Value = toml::from_str(&config)?;
    parsed["index"]["extraction_workers"] = toml::Value::Integer(2);
    parsed["index"]["queue_capacity"] = toml::Value::Integer(1);
    fs::write(&config_path, toml::to_string_pretty(&parsed)?)?;
    let output = run(project.path(), &["index"])?;
    assert!(stdout(&output).contains("indexed=2"));
    assert!(stdout(&output).contains("workers=2 queue=1"));
    let progress: serde_json::Value = serde_json::from_str(&fs::read_to_string(
        project.path().join("state/index-state.json"),
    )?)?;
    assert_eq!(progress["state"], "completed");
    assert_eq!(progress["total"], 2);
    assert_eq!(progress["completed"], 2);

    let output = run(project.path(), &["search", "surreal", "--mode", "hybrid"])?;
    assert!(stdout(&output).contains("surreal-vector-search.md"));

    let output = raw_run(project.path(), &["search", "surreal", "--mode", "semantic"])?;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("semantic retrieval is disabled"));

    let mut parsed: toml::Value = toml::from_str(&fs::read_to_string(&config_path)?)?;
    parsed["index"]["extraction_workers"] = toml::Value::Integer(1);
    parsed["index"]["queue_capacity"] = toml::Value::Integer(0);
    fs::write(&config_path, toml::to_string_pretty(&parsed)?)?;
    let architecture = architecture.to_string_lossy();
    let output = run(project.path(), &["index", architecture.as_ref()])?;
    assert!(stdout(&output).contains("unchanged=1"));
    assert!(stdout(&output).contains("removed=0"));
    assert!(stdout(&output).contains("workers=1 queue=0"));

    let output = run(project.path(), &["status", "--json"])?;
    assert!(stdout(&output).contains("\"files\": 2"));

    fs::remove_file(manual.join("filename-first.txt"))?;
    let output = run(project.path(), &["index"])?;
    assert!(stdout(&output).contains("removed=1"));

    let output = run(project.path(), &["status", "--json"])?;
    assert!(stdout(&output).contains("\"files\": 1"));
    Ok(())
}

#[cfg(unix)]
#[test]
fn project_daemon_has_exclusive_and_graceful_lifecycle() -> Result<()> {
    let project = tempfile::tempdir()?;
    fs::create_dir_all(project.path().join("raw"))?;
    fs::write(
        project.path().join("raw/daemon-check.txt"),
        "daemon lifecycle check",
    )?;
    run(project.path(), &["init", "--no-vector"])?;

    let output = run(project.path(), &["watch", "-d"])?;
    assert!(stdout(&output).contains("daemon started"));
    let mut guard = DaemonGuard::new(project.path());

    let output = run(project.path(), &["daemon", "status", "--json"])?;
    let status: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(status["running"], true);
    let first_pid = status["daemon"]["pid"].as_u64().unwrap_or_default();
    assert!(first_pid > 0);

    let output = run(project.path(), &["daemon", "restart", "--timeout", "15"])?;
    assert!(stdout(&output).contains("daemon stopped"));
    assert!(stdout(&output).contains("daemon started"));
    let output = run(project.path(), &["daemon", "status", "--json"])?;
    let status: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(status["running"], true);
    assert_ne!(status["daemon"]["pid"].as_u64(), Some(first_pid));

    let duplicate = raw_run(project.path(), &["daemon", "start"])?;
    assert!(!duplicate.status.success());
    assert!(String::from_utf8_lossy(&duplicate.stderr).contains("already running"));

    let output = run(project.path(), &["daemon", "stop", "--timeout", "15"])?;
    assert!(stdout(&output).contains("daemon stopped"));
    guard.disarm();

    let output = run(project.path(), &["daemon", "status", "--json"])?;
    let status: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(status["running"], false);
    assert_eq!(status["daemon"]["state"], "stopped");
    Ok(())
}

#[test]
fn install_and_uninstall_in_explicit_directory() -> Result<()> {
    let temporary = tempfile::tempdir()?;
    let install_dir = temporary.path().join("bin");
    let install_dir_string = install_dir.to_string_lossy();

    let output = Command::new(env!("CARGO_BIN_EXE_bunbup"))
        .args(["install", "--dir", install_dir_string.as_ref()])
        .output()?;
    if !output.status.success() {
        bail!(
            "install failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let executable = install_dir.join(if cfg!(windows) {
        "bunbup.exe"
    } else {
        "bunbup"
    });
    assert!(executable.is_file());

    let output = Command::new(&executable).arg("--version").output()?;
    assert!(output.status.success());
    assert!(stdout(&output).contains("bunbup 0.1.0"));

    let output = Command::new(env!("CARGO_BIN_EXE_bunbup"))
        .args(["uninstall", "--dir", install_dir_string.as_ref()])
        .output()?;
    if !output.status.success() {
        bail!(
            "uninstall failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    if !cfg!(windows) {
        assert!(!executable.exists());
    }
    Ok(())
}

fn run(project: &Path, args: &[&str]) -> Result<Output> {
    let output = raw_run(project, args)?;
    if !output.status.success() {
        bail!(
            "bunbup {:?} failed:\n{}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(output)
}

fn raw_run(project: &Path, args: &[&str]) -> Result<Output> {
    Ok(Command::new(env!("CARGO_BIN_EXE_bunbup"))
        .arg("--project")
        .arg(project)
        .args(args)
        .output()?)
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[cfg(unix)]
struct DaemonGuard {
    project: PathBuf,
    armed: bool,
}

#[cfg(unix)]
impl DaemonGuard {
    fn new(project: &Path) -> Self {
        Self {
            project: project.to_path_buf(),
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

#[cfg(unix)]
impl Drop for DaemonGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = Command::new(env!("CARGO_BIN_EXE_bunbup"))
                .arg("--project")
                .arg(&self.project)
                .args(["daemon", "stop", "--timeout", "1", "--force"])
                .output();
        }
    }
}
