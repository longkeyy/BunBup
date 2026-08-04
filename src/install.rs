use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

pub fn install(directory: Option<&Path>, force: bool) -> Result<()> {
    let source = std::env::current_exe().context("cannot locate the running BunBup executable")?;
    let target = target_path(directory)?;

    if same_file(&source, &target) {
        println!("already installed: {}", target.display());
        return Ok(());
    }
    if target.exists() && !force {
        bail!(
            "{} already exists; pass --force to replace it",
            target.display()
        );
    }

    let parent = target
        .parent()
        .context("installation target has no parent directory")?;
    fs::create_dir_all(parent)
        .with_context(|| permission_hint("create installation directory", parent))?;
    let temporary = parent.join(temporary_name());
    fs::copy(&source, &temporary)
        .with_context(|| permission_hint("copy BunBup executable", parent))?;
    set_executable(&temporary)?;
    if target.exists() {
        fs::remove_file(&target)
            .with_context(|| permission_hint("replace BunBup executable", &target))?;
    }
    fs::rename(&temporary, &target)
        .with_context(|| permission_hint("finish BunBup installation", &target))?;

    #[cfg(windows)]
    add_windows_user_path(parent)?;

    println!("installed: {}", target.display());
    println!("run: bunbup --help");
    Ok(())
}

pub fn uninstall(directory: Option<&Path>) -> Result<()> {
    let target = target_path(directory)?;
    if !target.exists() {
        println!("not installed: {}", target.display());
        return Ok(());
    }

    #[cfg(windows)]
    {
        remove_windows_user_path(
            target
                .parent()
                .context("installation target has no parent directory")?,
        )?;
        schedule_windows_removal(&target)?;
    }
    #[cfg(not(windows))]
    fs::remove_file(&target)
        .with_context(|| permission_hint("remove BunBup executable", &target))?;

    println!("uninstalled: {}", target.display());
    Ok(())
}

fn target_path(directory: Option<&Path>) -> Result<PathBuf> {
    let directory = match directory {
        Some(value) => value.to_path_buf(),
        None => default_install_directory()?,
    };
    Ok(directory.join(executable_name()))
}

#[cfg(unix)]
fn default_install_directory() -> Result<PathBuf> {
    Ok(PathBuf::from("/usr/local/bin"))
}

#[cfg(windows)]
fn default_install_directory() -> Result<PathBuf> {
    let local_app_data = std::env::var_os("LOCALAPPDATA")
        .context("LOCALAPPDATA is not set; pass --dir to choose an installation directory")?;
    Ok(PathBuf::from(local_app_data).join("Programs/BunBup/bin"))
}

#[cfg(not(any(unix, windows)))]
fn default_install_directory() -> Result<PathBuf> {
    bail!("this platform requires an explicit --dir")
}

#[cfg(windows)]
fn executable_name() -> &'static str {
    "bunbup.exe"
}

#[cfg(not(windows))]
fn executable_name() -> &'static str {
    "bunbup"
}

#[cfg(windows)]
fn temporary_name() -> &'static str {
    ".bunbup-install.exe"
}

#[cfg(not(windows))]
fn temporary_name() -> &'static str {
    ".bunbup-install"
}

fn same_file(source: &Path, target: &Path) -> bool {
    let Ok(source) = source.canonicalize() else {
        return false;
    };
    let Ok(target) = target.canonicalize() else {
        return false;
    };
    source == target
}

#[cfg(unix)]
fn set_executable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    fs::set_permissions(path, fs::Permissions::from_mode(0o755))
        .with_context(|| format!("cannot make {} executable", path.display()))
}

#[cfg(not(unix))]
fn set_executable(_path: &Path) -> Result<()> {
    Ok(())
}

fn permission_hint(action: &str, path: &Path) -> String {
    if cfg!(unix) && path.starts_with("/usr/local") {
        format!(
            "cannot {action} at {}; try running with sudo",
            path.display()
        )
    } else {
        format!("cannot {action} at {}", path.display())
    }
}

#[cfg(windows)]
fn add_windows_user_path(directory: &Path) -> Result<()> {
    update_windows_user_path(directory, true)
}

#[cfg(windows)]
fn remove_windows_user_path(directory: &Path) -> Result<()> {
    update_windows_user_path(directory, false)
}

#[cfg(windows)]
fn update_windows_user_path(directory: &Path, add: bool) -> Result<()> {
    use std::process::Command;

    const SCRIPT: &str = r#"
$target = $env:BUNBUP_PATH_TARGET.TrimEnd('\\')
$current = [Environment]::GetEnvironmentVariable('Path', 'User')
$parts = @($current -split ';' | Where-Object { $_ -and $_.TrimEnd('\\') -ine $target })
if ($env:BUNBUP_PATH_ACTION -eq 'add') { $parts += $target }
[Environment]::SetEnvironmentVariable('Path', ($parts -join ';'), 'User')
"#;
    let status = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", SCRIPT])
        .env("BUNBUP_PATH_TARGET", directory)
        .env("BUNBUP_PATH_ACTION", if add { "add" } else { "remove" })
        .status()
        .context("cannot update the Windows user PATH")?;
    if !status.success() {
        bail!("PowerShell could not update the Windows user PATH");
    }
    Ok(())
}

#[cfg(windows)]
fn schedule_windows_removal(target: &Path) -> Result<()> {
    use std::process::Command;

    const SCRIPT: &str =
        "Start-Sleep -Milliseconds 500; Remove-Item -LiteralPath $env:BUNBUP_REMOVE_TARGET -Force";
    Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-Command",
            SCRIPT,
        ])
        .env("BUNBUP_REMOVE_TARGET", target)
        .spawn()
        .context("cannot schedule removal of the running BunBup executable")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_directory_uses_platform_executable_name() {
        let target = target_path(Some(Path::new("work/bin"))).expect("target path");
        assert_eq!(target, Path::new("work/bin").join(executable_name()));
    }
}
