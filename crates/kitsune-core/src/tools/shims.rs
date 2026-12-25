//! Shims de `PATH` para la shell del agente (solo `rg`, `fd`, `du`, `jq`, `awk`).

use std::path::{Path, PathBuf};

use crate::tools::resolve::resolve_blood_binary;
use crate::tools::{ToolError, ToolErrorCode};

pub const SHIM_MAP: &[(&str, &str)] = &[
    ("rg", "bgrep"),
    ("fd", "bfd"),
    ("du", "bdu"),
    ("jq", "bjq"),
    ("awk", "bawk"),
];

/// Crea enlaces/copias de los shims activos que tengan binario Blood verificado.
pub fn create_shims(shims_dir: &Path, enabled: &[String]) -> Result<Vec<String>, ToolError> {
    std::fs::create_dir_all(shims_dir).map_err(|error| {
        ToolError::new(
            ToolErrorCode::ExecFailed,
            format!("no se pudo crear {}: {error}", shims_dir.display()),
        )
    })?;
    let mut created = Vec::new();
    for (alias, key) in SHIM_MAP {
        let wanted = enabled.iter().any(|item| item == alias || item == key);
        if !wanted {
            continue;
        }
        let Some(binary) = resolve_blood_binary(key) else {
            continue;
        };
        let file_name = if cfg!(windows) {
            format!("{alias}.exe")
        } else {
            alias.to_string()
        };
        let destination = shims_dir.join(file_name);
        if destination.exists() {
            let _ = std::fs::remove_file(&destination);
        }
        if std::fs::hard_link(&binary.path, &destination).is_err() {
            std::fs::copy(&binary.path, &destination).map_err(|error| {
                ToolError::new(
                    ToolErrorCode::ExecFailed,
                    format!("no se pudo crear shim {}: {error}", destination.display()),
                )
            })?;
        }
        created.push(alias.to_string());
    }
    Ok(created)
}

/// Construye un `PATH` con los shims y los binarios Blood delante.
pub fn build_path(shims_dir: &Path, extra_dirs: &[PathBuf], base: Option<&str>) -> String {
    let mut parts: Vec<PathBuf> = Vec::new();
    parts.push(shims_dir.to_path_buf());
    for dir in extra_dirs {
        if !parts.contains(dir) {
            parts.push(dir.clone());
        }
    }
    if let Some(base) = base {
        for dir in std::env::split_paths(base) {
            if !parts.contains(&dir) {
                parts.push(dir);
            }
        }
    }
    let joined = std::env::join_paths(parts).unwrap_or_default();
    joined.to_string_lossy().to_string()
}
