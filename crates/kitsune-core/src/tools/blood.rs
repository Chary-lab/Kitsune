//! Herramientas `blood_run` y `blood_test`: ejecutan y validan módulos `.blood`
//! del workspace con el compilador Blood local (paquete o `.cache`).
//!
//! - `blood_run`: compila y ejecuta un script/entrada `.blood`.
//! - `blood_test`: ejecuta tests (`--engine vm` por defecto, o `native`).
//!
//! El entorno del subproceso se sanea (sin claves) y, si existe un Clang en
//! caché, se inyecta `BLOOD_CC` para compilaciones nativas.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::tools::args::{arg_bool, arg_str, arg_u64, truncate_text};
use crate::tools::fs::validate_path;
use crate::tools::process::{run, ProcessOutput, RunOptions};
use crate::tools::resolve::find_in_path;
use crate::tools::shell::sanitized_env;
use crate::tools::{ToolError, ToolErrorCode, ToolMeta, ToolOutput};
use crate::ContentBlock;

const MAX_OUTPUT_BYTES: usize = 65_536;

fn exe_name(stem: &str) -> String {
    if cfg!(windows) {
        format!("{stem}.exe")
    } else {
        stem.to_string()
    }
}

fn cache_roots(root: &Path) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(repo) = crate::tools::repo_root() {
        roots.push(repo.join(".cache"));
    }
    let local = root.join(".cache");
    if !roots.iter().any(|existing| existing == &local) {
        roots.push(local);
    }
    roots
}

/// Busca el binario `blood` (env `KITSUNE_BLOOD_BIN`, PATH o `.cache/blood-*`).
pub fn find_blood_binary(root: &Path) -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("KITSUNE_BLOOD_BIN") {
        let path = PathBuf::from(explicit.trim());
        if !explicit.trim().is_empty() && path.is_file() {
            return Some(path);
        }
    }
    if let Some(found) = find_in_path("blood") {
        return Some(found);
    }
    for cache in cache_roots(root) {
        let Ok(entries) = std::fs::read_dir(&cache) else {
            continue;
        };
        let mut dirs: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.is_dir()
                    && path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .map(|name| name.starts_with("blood-"))
                        .unwrap_or(false)
            })
            .collect();
        dirs.sort();
        dirs.reverse();
        for dir in dirs {
            for candidate in [
                dir.join("bin").join(exe_name("blood")),
                dir.join(exe_name("blood")),
            ] {
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

/// Busca `clang` (env `BLOOD_CC`, PATH o `.cache/llvm/*/bin`).
pub fn find_clang(root: &Path) -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("BLOOD_CC") {
        let path = PathBuf::from(explicit.trim());
        if !explicit.trim().is_empty() && path.is_file() {
            return Some(path);
        }
    }
    if let Some(found) = find_in_path("clang") {
        return Some(found);
    }
    for cache in cache_roots(root) {
        let llvm = cache.join("llvm");
        let Ok(entries) = std::fs::read_dir(&llvm) else {
            continue;
        };
        let mut dirs: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
        dirs.sort();
        dirs.reverse();
        for dir in dirs {
            for candidate in [
                dir.join("bin").join(exe_name("clang")),
                dir.join("bin").join("clang"),
            ] {
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

/// Directorio de almacén Blood usado por las herramientas (`KITSUNE_BLOOD_DB` o
/// `KITSUNE_HOME/blood-store`).
pub fn default_store_dir() -> PathBuf {
    if let Ok(value) = std::env::var("KITSUNE_BLOOD_DB") {
        if !value.trim().is_empty() {
            return PathBuf::from(value.trim());
        }
    }
    crate::Paths::from_env().home.join("blood-store")
}

fn has_manifest(dir: &Path) -> bool {
    dir.join("package.blood").is_file() || dir.join("workspace.blood").is_file()
}

fn find_package_ancestor(start: &Path, root: &Path) -> Option<PathBuf> {
    let root_canon = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut current = if start.is_file() {
        start.parent()?.to_path_buf()
    } else {
        start.to_path_buf()
    };
    loop {
        if has_manifest(&current) {
            return Some(current);
        }
        let current_canon = std::fs::canonicalize(&current).unwrap_or_else(|_| current.clone());
        if current_canon == root_canon {
            return None;
        }
        current = current.parent()?.to_path_buf();
    }
}

/// Localiza el paquete Blood por defecto del workspace (`package.blood`,
/// `blood/package.blood` o un subdirectorio de primer nivel con manifiesto).
fn default_package_dir(root: &Path) -> Option<PathBuf> {
    if has_manifest(root) {
        return Some(root.to_path_buf());
    }
    for relative in ["blood", "modules", "tools/blood"] {
        let candidate = root.join(relative);
        if has_manifest(&candidate) {
            return Some(candidate);
        }
    }
    let mut children: Vec<PathBuf> = std::fs::read_dir(root)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir() && has_manifest(path))
        .collect();
    children.sort();
    children.into_iter().next()
}

fn sanitized_blood_env(clang: Option<&Path>) -> Vec<(String, String)> {
    let mut extra_dirs = Vec::new();
    if let Some(clang) = clang {
        if let Some(dir) = clang.parent() {
            extra_dirs.push(dir.to_path_buf());
        }
    }
    let shims_dir = crate::Paths::from_env().shims_dir();
    let mut env = sanitized_env(&shims_dir, &extra_dirs, &HashMap::new());
    if let Some(clang) = clang {
        env.retain(|(key, _)| !key.eq_ignore_ascii_case("BLOOD_CC"));
        env.push(("BLOOD_CC".to_string(), clang.to_string_lossy().to_string()));
    }
    env
}

fn relative_arg(cwd: &Path, path: &Path) -> String {
    match path.strip_prefix(cwd) {
        Ok(rel) => rel.to_string_lossy().replace('\\', "/"),
        Err(_) => path.to_string_lossy().replace('\\', "/"),
    }
}

fn format_output(
    program: &Path,
    output: ProcessOutput,
    backend: String,
    elapsed_ms: u64,
    timeout_ms: u64,
) -> Result<ToolOutput, ToolError> {
    if output.timed_out {
        return Err(ToolError::new(
            ToolErrorCode::Timeout,
            format!("blood superó el tiempo límite de {timeout_ms} ms"),
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let mut text = String::new();
    if !stdout.trim_end().is_empty() {
        text.push_str(stdout.trim_end());
    }
    if !stderr.trim_end().is_empty() {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str("[stderr]\n");
        text.push_str(stderr.trim_end());
    }
    if text.is_empty() {
        text.push_str("(sin salida)");
    }
    let code = output.code.unwrap_or(-1);
    let (text, truncated) = truncate_text(&text, MAX_OUTPUT_BYTES);
    Ok(ToolOutput {
        content: vec![ContentBlock::Text { text: text.clone() }],
        is_error: code != 0,
        metadata: ToolMeta {
            backend,
            truncated: truncated || output.truncated,
            bytes_out: text.len() as u64,
            duration_ms: elapsed_ms,
            extra: json!({
                "exit_code": code,
                "blood": program.display().to_string(),
            }),
        },
    })
}

fn execute_blood(
    root: &Path,
    cwd: &Path,
    clang: Option<&Path>,
    store_dir: &Path,
    args: &[String],
    timeout_ms: u64,
    backend: &str,
) -> Result<ToolOutput, ToolError> {
    let program = find_blood_binary(root).ok_or_else(|| {
        ToolError::new(
            ToolErrorCode::ToolUnavailable,
            "no se encontró el binario `blood` (instala Blood 0.0.22, añádelo al PATH o define KITSUNE_BLOOD_BIN)",
        )
    })?;
    std::fs::create_dir_all(store_dir).map_err(|error| {
        ToolError::new(
            ToolErrorCode::ExecFailed,
            format!(
                "no se pudo crear el almacén Blood {}: {error}",
                store_dir.display()
            ),
        )
    })?;
    let env = sanitized_blood_env(clang);
    let options = RunOptions {
        cwd: Some(cwd.to_path_buf()),
        env,
        timeout: Some(Duration::from_millis(timeout_ms)),
        max_bytes: MAX_OUTPUT_BYTES * 4,
        stdin: None,
    };
    let start = Instant::now();
    let output = run(&program, args, &options).map_err(|error| {
        ToolError::new(
            ToolErrorCode::ExecFailed,
            format!("no se pudo ejecutar blood: {error}"),
        )
    })?;
    let elapsed_ms = start.elapsed().as_millis() as u64;
    format_output(
        &program,
        output,
        backend.to_string(),
        elapsed_ms,
        timeout_ms,
    )
}

fn base_args(store_dir: &Path) -> Vec<String> {
    vec![
        "--db".to_string(),
        store_dir.to_string_lossy().to_string(),
        "--color".to_string(),
        "never".to_string(),
    ]
}

/// Ejecuta un script `.blood` del workspace (`blood run <archivo> [-- args]`).
pub fn blood_run(root: &Path, arguments: &Value) -> Result<ToolOutput, ToolError> {
    let raw = arg_str(arguments, "file")
        .or_else(|| arg_str(arguments, "path"))
        .ok_or_else(|| ToolError::new(ToolErrorCode::InvalidArgs, "falta 'file' (.blood)"))?;
    let file = validate_path(root, &raw, true)?;
    if !file.is_file() {
        return Err(ToolError::new(
            ToolErrorCode::InvalidArgs,
            format!("no es un archivo .blood: {raw}"),
        ));
    }
    let cwd = find_package_ancestor(&file, root).unwrap_or_else(|| {
        file.parent()
            .map(|parent| parent.to_path_buf())
            .unwrap_or_else(|| root.to_path_buf())
    });
    let timeout_ms = arg_u64(arguments, "timeout_ms")
        .unwrap_or(120_000)
        .clamp(1_000, 600_000);
    let clang = find_clang(root);
    let store_dir = default_store_dir();
    let mut args = base_args(&store_dir);
    args.push("run".to_string());
    args.push(relative_arg(&cwd, &file));
    if let Some(extra) = arguments.get("args").and_then(|value| value.as_array()) {
        if !extra.is_empty() {
            args.push("--".to_string());
            for item in extra {
                if let Some(text) = item.as_str() {
                    args.push(text.to_string());
                }
            }
        }
    }
    execute_blood(
        root,
        &cwd,
        clang.as_deref(),
        &store_dir,
        &args,
        timeout_ms,
        "blood:run",
    )
}

/// Ejecuta los tests Blood (`blood test [--engine vm|native] [target]`).
pub fn blood_test(root: &Path, arguments: &Value) -> Result<ToolOutput, ToolError> {
    let store_dir = default_store_dir();
    blood_test_with_store(root, arguments, &store_dir)
}

fn resolve_test_target(
    root: &Path,
    raw_target: Option<&str>,
) -> Result<(PathBuf, Option<String>), ToolError> {
    match raw_target {
        Some(raw) => {
            let target = validate_path(root, raw, true)?;
            if target.is_file() {
                let package = find_package_ancestor(&target, root).ok_or_else(|| {
                    ToolError::new(
                        ToolErrorCode::NotFound,
                        format!("no se encontró package.blood para {raw}"),
                    )
                })?;
                let rel = relative_arg(&package, &target);
                Ok((package, Some(rel)))
            } else {
                let package = find_package_ancestor(&target, root)
                    .or_else(|| default_package_dir(&target))
                    .ok_or_else(|| {
                        ToolError::new(
                            ToolErrorCode::NotFound,
                            format!("no se encontró package.blood en {raw}"),
                        )
                    })?;
                Ok((package, None))
            }
        }
        None => {
            let package = default_package_dir(root).ok_or_else(|| {
                ToolError::new(
                    ToolErrorCode::NotFound,
                    "no hay package.blood en el workspace (crea blood/package.blood)",
                )
            })?;
            Ok((package, None))
        }
    }
}

fn blood_test_with_store(
    root: &Path,
    arguments: &Value,
    store_dir: &Path,
) -> Result<ToolOutput, ToolError> {
    let timeout_ms = arg_u64(arguments, "timeout_ms")
        .unwrap_or(180_000)
        .clamp(1_000, 600_000);
    let engine = arg_str(arguments, "engine")
        .map(|value| value.trim().to_ascii_lowercase())
        .unwrap_or_else(|| "vm".to_string());
    if engine != "vm" && engine != "native" {
        return Err(ToolError::new(
            ToolErrorCode::InvalidArgs,
            "engine debe ser 'vm' o 'native'",
        ));
    }
    let raw_target = arg_str(arguments, "target")
        .or_else(|| arg_str(arguments, "path"))
        .or_else(|| arg_str(arguments, "file"));
    let (cwd, target_arg) = resolve_test_target(root, raw_target.as_deref())?;
    let clang = find_clang(root);
    let mut args = base_args(store_dir);
    args.push("test".to_string());
    args.push("--engine".to_string());
    args.push(engine);
    if arg_bool(arguments, "list").unwrap_or(false) {
        args.push("--list".to_string());
    }
    if let Some(filter) = arg_str(arguments, "filter").or_else(|| arg_str(arguments, "pattern")) {
        if !filter.trim().is_empty() {
            args.push("-k".to_string());
            args.push(filter);
        }
    }
    if let Some(target) = target_arg {
        args.push(target);
    }
    let clang_for_native = clang.as_deref();
    execute_blood(
        root,
        &cwd,
        clang_for_native,
        store_dir,
        &args,
        timeout_ms,
        "blood:test",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kitsune-v2-blood-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn encuentra_paquete_y_rechaza_escape() {
        let root = temp_dir("paths");
        let pkg = root.join("blood");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(pkg.join("package.blood"), "Package { name: \"x\" }").unwrap();
        std::fs::write(pkg.join("main.blood"), "namespace x\n").unwrap();
        assert_eq!(default_package_dir(&root).as_deref(), Some(pkg.as_path()));
        let file = pkg.join("main.blood");
        assert_eq!(
            find_package_ancestor(&file, &root).as_deref(),
            Some(pkg.as_path())
        );
        let err = blood_run(&root, &json!({"file": "../fuera.blood"})).unwrap_err();
        assert!(matches!(
            err.code,
            ToolErrorCode::NotAllowed | ToolErrorCode::NotFound
        ));
        let err = blood_test(&root, &json!({"engine": "invalido"})).unwrap_err();
        assert_eq!(err.code, ToolErrorCode::InvalidArgs);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn target_directorio_raiz_usa_el_paquete_blood_por_defecto() {
        let root = temp_dir("target-root");
        let pkg = root.join("blood");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(pkg.join("package.blood"), "Package { name: \"x\" }").unwrap();
        std::fs::write(pkg.join("main.blood"), "namespace x\n").unwrap();
        let pkg_canon = std::fs::canonicalize(&pkg).unwrap();
        let (cwd, target) = resolve_test_target(&root, Some(".")).expect("raíz debe resolver");
        assert_eq!(cwd, pkg_canon);
        assert_eq!(target, None);
        let (_, file_target) =
            resolve_test_target(&root, Some("blood/main.blood")).expect("archivo del paquete");
        assert_eq!(file_target.as_deref(), Some("main.blood"));
        let err = resolve_test_target(&root, Some("../fuera")).unwrap_err();
        assert!(matches!(
            err.code,
            ToolErrorCode::NotAllowed | ToolErrorCode::NotFound
        ));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ejecuta_tests_blood_del_workspace_si_hay_compilador() {
        let Some(repo) = crate::tools::repo_root() else {
            return;
        };
        let module = repo.join("blood").join("harness.blood");
        if !module.is_file() || find_blood_binary(&repo).is_none() {
            return;
        }
        let store = temp_dir("store");
        let outcome = blood_test_with_store(
            &repo,
            &json!({"file": "blood/harness.blood", "engine": "vm"}),
            &store,
        );
        let output = outcome.expect("blood test debe ejecutarse");
        assert!(
            !output.is_error,
            "blood test falló: {}",
            output.plain_text()
        );
        let text = output.plain_text();
        assert!(
            text.contains("passed=4") || text.contains("passed="),
            "salida: {text}"
        );
        let _ = std::fs::remove_dir_all(&store);
    }
}
