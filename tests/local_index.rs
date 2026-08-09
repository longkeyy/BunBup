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
    fs::write(
        project.path().join("outside-raw.txt"),
        "must not be indexed",
    )?;
    fs::write(project.path().join("raw/.bunignore"), "ignored.txt\n")?;
    fs::write(
        project.path().join("raw/ignored.txt"),
        "must also be ignored",
    )?;

    run(project.path(), &["--data-dir", "state", "init"])?;
    let config_path = project.path().join(".bunbup/config.toml");
    let config = fs::read_to_string(&config_path)?;
    assert!(config.contains("data_dir = \"state\""));
    assert!(config.contains("roots = [\"raw\"]"));
    assert!(config.contains("engine = \"rocksdb\""));
    assert!(config.contains("write_batch_size = 1000"));
    assert!(config.contains("[index.body]"));
    assert!(config.contains("enabled = false"));
    assert!(config.contains("engine = \"xberg\""));
    assert!(config.contains("fallback = true"));
    assert!(config.contains("[index.writer]"));
    assert!(config.contains("batch_records = 1000"));
    assert!(config.contains("batch_bytes_mb = 16"));
    assert!(config.contains("flush_interval_ms = 500"));
    assert!(config.contains("identity = false"));
    assert!(config.contains("body_enabled = false"));
    assert!(config.contains("ocr = false"));
    let parsed: toml::Value = toml::from_str(&config)?;
    assert_eq!(
        parsed["extraction"]["ocr_languages"][0].as_str(),
        Some("chi_sim")
    );
    assert_eq!(
        parsed["extraction"]["ocr_languages"][1].as_str(),
        Some("eng")
    );
    let output = run(project.path(), &["config", "--help"])?;
    assert!(stdout(&output).contains("bunbup config list"));
    let output = run(project.path(), &["config", "list"])?;
    let catalog = stdout(&output);
    assert!(catalog.contains("index.extraction_workers"));
    assert!(catalog.contains("aliases: index.workers, extraction_workers"));
    assert!(catalog.contains("index.writer.batch_records = 1000"));
    assert!(catalog.contains("index.fulltext.name = on"));
    assert!(catalog.contains("storage.engine = rocksdb"));
    assert!(catalog.contains("storage.write_batch_size = 1000"));
    let output = run(project.path(), &["config", "list", "--json"])?;
    let catalog: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    let workers = catalog["settings"]
        .as_array()
        .and_then(|settings| {
            settings
                .iter()
                .find(|setting| setting["key"] == "index.extraction_workers")
        })
        .expect("index.extraction_workers setting");
    assert!(workers["current"].as_u64().is_some_and(|value| value > 0));
    assert_eq!(catalog["capabilities"][1]["key"], "index.fulltext.name");
    assert_eq!(catalog["capabilities"][1]["current"], true);

    run(project.path(), &["config", "set", "extraction_workers=2"])?;
    run(project.path(), &["config", "set", "queue_capacity=1"])?;
    run(project.path(), &["config", "set", "storage.batch_size=2"])?;
    run(project.path(), &["config", "set", "writer.batch_records=2"])?;
    run(
        project.path(),
        &["config", "set", "index.writer.batch_bytes_mb=8"],
    )?;
    run(
        project.path(),
        &["config", "set", "index.writer.flush_interval_ms=250"],
    )?;
    let output = run(project.path(), &["config", "show"])?;
    assert!(stdout(&output).contains("extraction_workers = 2"));
    assert!(stdout(&output).contains("queue_capacity = 1"));
    assert!(stdout(&output).contains("write_batch_size = 2"));
    assert!(stdout(&output).contains("batch_records = 2"));
    assert!(stdout(&output).contains("batch_bytes_mb = 8"));
    assert!(stdout(&output).contains("flush_interval_ms = 250"));
    let output = run(project.path(), &["index"])?;
    assert!(stdout(&output).contains("indexed=2"));
    assert!(stdout(&output).contains("workers=2 queue=1"));
    assert!(stdout(&output).contains("engine=rocksdb write_batch=2"));
    let progress: serde_json::Value = serde_json::from_str(&fs::read_to_string(
        project.path().join("state/index-state.json"),
    )?)?;
    assert_eq!(progress["state"], "completed");
    assert_eq!(progress["total"], 2);
    assert_eq!(progress["completed"], 2);
    let output = run(project.path(), &["status", "--json"])?;
    assert!(stdout(&output).contains("\"chunks\": 0"));
    assert!(stdout(&output).contains("\"storage_engine\": \"rocksdb\""));
    assert!(stdout(&output).contains("\"files\": 2"));

    let output = run(project.path(), &["search", "surreal", "--mode", "hybrid"])?;
    assert!(stdout(&output).contains("surreal-vector-search.md"));

    let output = run(project.path(), &["search", "HNSW", "--mode", "hybrid"])?;
    assert!(stdout(&output).is_empty());
    let output = raw_run(
        project.path(),
        &["search", "HNSW", "--mode", "hybrid", "--body"],
    )?;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("index.body"));

    run(
        project.path(),
        &[
            "config",
            "enable",
            "index.fulltext.body",
            "search.fulltext.body",
        ],
    )?;
    let output = run(project.path(), &["index"])?;
    assert!(stdout(&output).contains("indexed=2"));
    let output = run(
        project.path(),
        &["search", "HNSW", "--mode", "hybrid", "--body"],
    )?;
    assert!(stdout(&output).contains("surreal-vector-search.md"));
    let output = run(
        project.path(),
        &["search", "HNSW", "--mode", "fulltext", "--body"],
    )?;
    assert!(stdout(&output).contains("surreal-vector-search.md"));

    let output = raw_run(project.path(), &["search", "surreal", "--mode", "semantic"])?;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("no vector search lane"));

    run(project.path(), &["config", "set", "index.workers", "1"])?;
    run(project.path(), &["config", "set", "index.queue", "0"])?;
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

#[test]
fn enabling_body_and_anydoc_supplements_metadata_only_records() -> Result<()> {
    let project = tempfile::tempdir()?;
    fs::create_dir_all(project.path().join("raw"))?;
    fs::write(
        project.path().join("raw/inventory.csv"),
        "item,count\nkeyboard,2\n",
    )?;
    fs::write(
        project.path().join("raw/readme.txt"),
        "plain text remains on the existing extraction pipeline",
    )?;
    let output = Command::new(env!("CARGO_BIN_EXE_bunbup"))
        .arg("init")
        .arg(project.path())
        .output()?;
    if !output.status.success() {
        bail!(
            "bunbup init shortcut failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let output = run(project.path(), &["index"])?;
    assert!(stdout(&output).contains("indexed=2"));
    let output = run(project.path(), &["status", "--json"])?;
    assert!(stdout(&output).contains("\"chunks\": 0"));
    assert_eq!(
        fs::read_dir(project.path().join(".bunbup/data/cache/extracted"))?.count(),
        0
    );

    run(project.path(), &["config", "set", "body.engine", "anydoc"])?;
    run(
        project.path(),
        &[
            "config",
            "enable",
            "index.fulltext.body",
            "search.fulltext.body",
        ],
    )?;

    let output = run(project.path(), &["index"])?;
    assert!(stdout(&output).contains("indexed=2"));
    let cache_dir = project.path().join(".bunbup/data/cache/extracted");
    let markdown = fs::read_dir(&cache_dir)?
        .filter_map(std::result::Result::ok)
        .find(|entry| entry.path().extension().is_some_and(|value| value == "md"))
        .map(|entry| entry.path());
    let markdown = markdown.expect("AnyDoc should create a Markdown body cache");
    let content = fs::read_to_string(markdown)?;
    assert!(content.contains("keyboard"));
    assert!(content.contains('|'));

    let output = run(project.path(), &["search", "keyboard"])?;
    assert!(stdout(&output).is_empty());
    let output = run(project.path(), &["search", "keyboard", "--body"])?;
    assert!(stdout(&output).contains("inventory.csv"));

    run(project.path(), &["config", "enable", "search.body"])?;
    let output = run(project.path(), &["search", "keyboard"])?;
    assert!(stdout(&output).contains("inventory.csv"));
    let output = run(project.path(), &["search", "keyboard", "--no-body"])?;
    assert!(stdout(&output).is_empty());

    let output = run(project.path(), &["index"])?;
    assert!(stdout(&output).contains("unchanged=2"));

    run(project.path(), &["config", "disable", "index.body"])?;
    let output = run(project.path(), &["index"])?;
    assert!(stdout(&output).contains("indexed=2"));
    let output = run(project.path(), &["status", "--json"])?;
    assert!(stdout(&output).contains("\"chunks\": 0"));
    assert_eq!(fs::read_dir(cache_dir)?.count(), 0);
    Ok(())
}

#[test]
fn project_root_fallback_honors_bunignore_and_internal_exclusions() -> Result<()> {
    let project = tempfile::tempdir()?;
    fs::create_dir_all(project.path().join("notes/private"))?;
    fs::write(project.path().join("notes/visible.txt"), "visible document")?;
    fs::write(
        project.path().join("notes/private/secret.txt"),
        "ignored secret",
    )?;
    fs::write(project.path().join("ignored.tmp"), "ignored temporary")?;
    fs::write(project.path().join(".bunignore"), "*.tmp\nnotes/private/\n")?;

    run(project.path(), &["init"])?;
    let config = fs::read_to_string(project.path().join(".bunbup/config.toml"))?;
    assert!(config.contains("data_dir = \".bunbup/data\""));
    assert!(config.contains("roots = [\".\"]"));

    let output = run(project.path(), &["index"])?;
    assert!(stdout(&output).contains("discovered=1"));
    let output = run(project.path(), &["status", "--json"])?;
    assert!(stdout(&output).contains("\"files\": 1"));
    let output = run(project.path(), &["search", "visible"])?;
    assert!(stdout(&output).contains("visible.txt"));
    let output = run(project.path(), &["search", "secret"])?;
    assert!(stdout(&output).is_empty());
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
    run(project.path(), &["init"])?;

    let output = run(project.path(), &["watch", "-d"])?;
    assert!(stdout(&output).contains("daemon started"));
    let mut guard = DaemonGuard::new(project.path());

    let output = run(project.path(), &["daemon", "status", "--json"])?;
    let status: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(status["running"], true);
    let first_pid = status["daemon"]["pid"].as_u64().unwrap_or_default();
    assert!(first_pid > 0);

    let output = run(project.path(), &["daemon", "restart", "--timeout", "30"])?;
    assert!(stdout(&output).contains("daemon stopped"));
    assert!(stdout(&output).contains("daemon started"));
    let output = run(project.path(), &["daemon", "status", "--json"])?;
    let status: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(status["running"], true);
    assert_ne!(status["daemon"]["pid"].as_u64(), Some(first_pid));

    let duplicate = raw_run(project.path(), &["daemon", "start"])?;
    assert!(!duplicate.status.success());
    assert!(String::from_utf8_lossy(&duplicate.stderr).contains("already running"));

    let output = run(project.path(), &["daemon", "stop", "--timeout", "30"])?;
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
    assert!(stdout(&output).contains(concat!("bunbup ", env!("CARGO_PKG_VERSION"))));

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
