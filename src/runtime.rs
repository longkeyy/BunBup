use std::{
    env,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};

pub fn onnx_runtime_library_name() -> &'static str {
    #[cfg(target_os = "windows")]
    {
        "onnxruntime.dll"
    }
    #[cfg(target_os = "macos")]
    {
        "libonnxruntime.dylib"
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        "libonnxruntime.so"
    }
}

pub fn onnx_runtime_companion_names() -> &'static [&'static str] {
    #[cfg(target_os = "windows")]
    {
        &["onnxruntime_providers_shared.dll"]
    }
    #[cfg(target_os = "macos")]
    {
        &["libonnxruntime_providers_shared.dylib"]
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        &["libonnxruntime_providers_shared.so"]
    }
}

pub fn resolve_onnx_runtime_library() -> Result<PathBuf> {
    if let Some(path) = env::var_os("ORT_DYLIB_PATH").filter(|value| !value.is_empty()) {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Ok(path);
        }
        bail!(
            "ORT_DYLIB_PATH does not point to a file: {}",
            path.display()
        );
    }

    let executable = env::current_exe().context("cannot locate the BunBup executable")?;
    let candidates = onnx_runtime_candidates(&executable);
    if let Some(path) = candidates.iter().find(|path| path.is_file()) {
        return Ok(path.clone());
    }

    let searched = candidates
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    bail!(
        "cannot find {}; searched: {searched}. Reinstall the complete BunBup release package or set ORT_DYLIB_PATH",
        onnx_runtime_library_name()
    )
}

pub fn packaged_runtime_directory(executable: &Path) -> Result<PathBuf> {
    let parent = executable
        .parent()
        .context("BunBup executable has no parent directory")?;
    Ok(parent.join("lib"))
}

pub fn installed_runtime_directory(executable: &Path) -> Result<PathBuf> {
    let parent = executable
        .parent()
        .context("BunBup executable has no parent directory")?;

    #[cfg(windows)]
    {
        Ok(parent.to_path_buf())
    }
    #[cfg(not(windows))]
    {
        if parent.file_name().is_some_and(|name| name == "bin")
            && let Some(prefix) = parent.parent()
        {
            return Ok(prefix.join("lib/bunbup"));
        }
        Ok(parent.join("lib/bunbup"))
    }
}

fn onnx_runtime_candidates(executable: &Path) -> Vec<PathBuf> {
    let Some(parent) = executable.parent() else {
        return Vec::new();
    };
    let name = onnx_runtime_library_name();
    let mut candidates = vec![parent.join(name), parent.join("lib").join(name)];
    if let Ok(directory) = installed_runtime_directory(executable) {
        candidates.push(directory.join(name));
    }
    candidates
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(not(windows))]
    fn installed_unix_binary_uses_prefix_lib_directory() {
        let executable = Path::new("/usr/local/bin/bunbup");
        assert_eq!(
            installed_runtime_directory(executable).expect("runtime directory"),
            Path::new("/usr/local/lib/bunbup")
        );
    }

    #[test]
    fn package_lib_directory_is_a_search_candidate() {
        let executable = Path::new("/tmp/bunbup-release/bunbup");
        assert!(
            onnx_runtime_candidates(executable)
                .contains(&Path::new("/tmp/bunbup-release/lib").join(onnx_runtime_library_name()))
        );
    }
}
