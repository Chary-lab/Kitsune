//! Adaptadores estructurados sobre las apps Blood (y su equivalente del sistema).

use std::path::Path;
use std::time::Duration;

use serde_json::{json, Value};

use crate::tools::args::{arg_bool, arg_str, arg_u64, truncate_text};
use crate::tools::fs::{relative_to, validate_path};
use crate::tools::process::{run, ProcessOutput, RunOptions};
use crate::tools::resolve::{resolve_binary, ResolvedBinary};
use crate::tools::{ToolError, ToolErrorCode, ToolMeta, ToolOutput};
use crate::ContentBlock;

const MAX_OUT: usize = 65_536;

fn backend_of(binary: &ResolvedBinary) -> String {
    format!("{}:{}", binary.origin.as_str(), binary.key)
}

fn text_output(text: String, backend: String, truncated: bool, extra: Value) -> ToolOutput {
    let (text, was_truncated) = truncate_text(&text, MAX_OUT);
    let bytes = text.len() as u64;
    ToolOutput {
        content: vec![ContentBlock::Text { text }],
        is_error: false,
        metadata: ToolMeta {
            backend,
            truncated: truncated || was_truncated,
            bytes_out: bytes,
            duration_ms: 0,
            extra,
        },
    }
}

fn run_adapter(
    key: &str,
    system: &[&str],
    argv: &[String],
    root: &Path,
    timeout_secs: u64,
) -> Result<(ResolvedBinary, ProcessOutput), ToolError> {
    let binary = resolve_binary(key, system).ok_or_else(|| {
        let hint = if system.is_empty() {
            format!("instala la suite Blood (falta '{key}')")
        } else {
            format!("instala la suite Blood o '{}' en el PATH", system.join("/"))
        };
        ToolError::new(
            ToolErrorCode::ToolUnavailable,
            format!("herramienta '{key}' no disponible: {hint}"),
        )
    })?;
    let opts = RunOptions {
        cwd: Some(root.to_path_buf()),
        env: crate::tools::shell::sanitized_tool_env(),
        timeout: Some(Duration::from_secs(timeout_secs)),
        max_bytes: 2 * 1024 * 1024,
        stdin: None,
    };
    let output = run(&binary.path, argv, &opts).map_err(|error| {
        ToolError::new(
            ToolErrorCode::ExecFailed,
            format!("no se pudo ejecutar {}: {error}", binary.path.display()),
        )
    })?;
    if output.timed_out {
        return Err(ToolError::new(
            ToolErrorCode::Timeout,
            format!("'{key}' superó el tiempo límite de {timeout_secs}s"),
        ));
    }
    Ok((binary, output))
}

fn clean_path(text: &str) -> String {
    let normalized = text.replace('\\', "/");
    normalized
        .strip_prefix("./")
        .unwrap_or(&normalized)
        .to_string()
}

fn stderr_text(output: &ProcessOutput) -> String {
    let text = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if text.is_empty() {
        format!("código de salida {:?}", output.code)
    } else {
        text
    }
}

/// `grep` → `bgrep --json` (o `rg --json`).
pub fn grep(root: &Path, args: &Value) -> Result<ToolOutput, ToolError> {
    let pattern = arg_str(args, "pattern")
        .filter(|p| !p.is_empty())
        .ok_or_else(|| ToolError::new(ToolErrorCode::InvalidArgs, "falta 'pattern'"))?;
    if pattern.len() > 4096 {
        return Err(ToolError::new(
            ToolErrorCode::InvalidArgs,
            "patrón demasiado largo",
        ));
    }
    let raw_path = arg_str(args, "path").unwrap_or_else(|| ".".to_string());
    let path = validate_path(root, &raw_path, true)?;
    let files_only = arg_bool(args, "files_only").unwrap_or(false);
    let max_matches = arg_u64(args, "max_matches").unwrap_or(100).clamp(1, 500) as usize;

    let mut argv: Vec<String> = vec!["--json".into()];
    if files_only {
        argv.push("-l".into());
    }
    if arg_bool(args, "fixed").unwrap_or(false) {
        argv.push("-F".into());
    }
    if arg_bool(args, "ignore_case").unwrap_or(false) {
        argv.push("-i".into());
    }
    if arg_bool(args, "word").unwrap_or(false) {
        argv.push("-w".into());
    }
    if arg_bool(args, "hidden").unwrap_or(false) {
        argv.push("--hidden".into());
    }
    if arg_bool(args, "no_ignore").unwrap_or(false) {
        argv.push("--no-ignore".into());
    }
    if let Some(context) = arg_u64(args, "context") {
        if context > 0 {
            argv.push("-C".into());
            argv.push(context.min(5).to_string());
        }
    }
    argv.push("-m".into());
    argv.push(max_matches.to_string());
    match args.get("glob") {
        Some(Value::String(glob)) => {
            argv.push("-g".into());
            argv.push(glob.clone());
        }
        Some(Value::Array(globs)) => {
            for glob in globs.iter().filter_map(|v| v.as_str()) {
                argv.push("-g".into());
                argv.push(glob.to_string());
            }
        }
        _ => {}
    }
    if let Some(kind) = arg_str(args, "type") {
        argv.push("-t".into());
        argv.push(kind);
    }
    argv.push("--".into());
    argv.push(pattern);
    argv.push(relative_to(root, &path));

    let (binary, output) = run_adapter("bgrep", &["rg"], &argv, root, 30)?;
    let backend = backend_of(&binary);
    let code = output.code.unwrap_or(-1);
    if code != 0 && code != 1 {
        return Err(ToolError::new(
            ToolErrorCode::InvalidArgs,
            format!("bgrep falló: {}", stderr_text(&output)),
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut lines: Vec<String> = Vec::new();
    if files_only {
        for line in stdout.lines().take(max_matches) {
            if !line.trim().is_empty() {
                lines.push(line.to_string());
            }
        }
    } else {
        for line in stdout.lines() {
            if lines.len() >= max_matches {
                break;
            }
            let Ok(event) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            if event.get("type").and_then(|v| v.as_str()) != Some("match") {
                continue;
            }
            let Some(data) = event.get("data") else {
                continue;
            };
            let path_text = clean_path(
                data.pointer("/path/text")
                    .and_then(|v| v.as_str())
                    .unwrap_or("?"),
            );
            let line_number = data
                .get("line_number")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let text = data
                .pointer("/lines/text")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            lines.push(format!("{path_text}:{line_number}: {}", text.trim_end()));
        }
    }
    let found = lines.len();
    let text = if found == 0 {
        "Sin coincidencias.".to_string()
    } else {
        let mut body = lines.join("\n");
        if found >= max_matches {
            body.push_str(&format!(
                "\n[{max_matches} coincidencias; límite alcanzado]"
            ));
        }
        body
    };
    Ok(text_output(
        text,
        backend,
        output.truncated,
        json!({"matches": found, "limit": max_matches}),
    ))
}

/// `glob` → `bfd` (o `fd`).
pub fn glob(root: &Path, args: &Value) -> Result<ToolOutput, ToolError> {
    let raw_path = arg_str(args, "path").unwrap_or_else(|| ".".to_string());
    let path = validate_path(root, &raw_path, true)?;
    let max_results = arg_u64(args, "max_results").unwrap_or(200).clamp(1, 1000);
    let mut argv: Vec<String> = vec!["--format".into(), "{}".into()];
    if arg_bool(args, "absolute").unwrap_or(false) {
        argv.push("--absolute-path".into());
    }
    if arg_bool(args, "hidden").unwrap_or(false) {
        argv.push("-H".into());
    }
    if arg_bool(args, "no_ignore").unwrap_or(false) {
        argv.push("-I".into());
    }
    let kind = arg_str(args, "kind").unwrap_or_else(|| "f".to_string());
    argv.push("-t".into());
    argv.push(kind);
    if let Some(Value::Array(exts)) = args.get("extensions") {
        for ext in exts.iter().filter_map(|v| v.as_str()) {
            argv.push("-e".into());
            argv.push(ext.to_string());
        }
    }
    if let Some(depth) = arg_u64(args, "max_depth") {
        argv.push("-d".into());
        argv.push(depth.clamp(1, 20).to_string());
    }
    if let Some(size) = arg_str(args, "min_size") {
        argv.push("-S".into());
        argv.push(format!("+{size}"));
    }
    if let Some(size) = arg_str(args, "max_size") {
        argv.push("-S".into());
        argv.push(format!("-{size}"));
    }
    if let Some(within) = arg_str(args, "changed_within") {
        argv.push("--changed-within".into());
        argv.push(within);
    }
    argv.push("--max-results".into());
    argv.push(max_results.to_string());
    let regex = arg_bool(args, "regex").unwrap_or(false);
    if let Some(pattern) = arg_str(args, "pattern") {
        if regex {
            argv.push("--regex".into());
        } else {
            argv.push("-g".into());
        }
        argv.push(pattern);
    }
    argv.push(relative_to(root, &path));

    let (binary, output) = run_adapter("bfd", &["fd"], &argv, root, 20)?;
    let backend = backend_of(&binary);
    if output.code != Some(0) {
        return Err(ToolError::new(
            ToolErrorCode::InvalidArgs,
            format!("bfd falló: {}", stderr_text(&output)),
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let files: Vec<String> = stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(clean_path)
        .collect();
    let text = if files.is_empty() {
        "Sin archivos que coincidan.".to_string()
    } else {
        files.join("\n")
    };
    Ok(text_output(
        text,
        backend,
        output.truncated,
        json!({"count": files.len()}),
    ))
}

/// `json_query` → `bjq` (o `jq`).
pub fn json_query(root: &Path, args: &Value) -> Result<ToolOutput, ToolError> {
    let filter = arg_str(args, "filter")
        .filter(|f| !f.is_empty())
        .ok_or_else(|| ToolError::new(ToolErrorCode::InvalidArgs, "falta 'filter'"))?;
    if filter.chars().count() > 4096 {
        return Err(ToolError::new(
            ToolErrorCode::InvalidArgs,
            "filtro demasiado largo",
        ));
    }
    let raw_files: Vec<String> = match args.get("files") {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|v| v.as_str())
            .map(|s| s.to_string())
            .collect(),
        Some(Value::String(file)) => vec![file.clone()],
        _ => Vec::new(),
    };
    if raw_files.is_empty() {
        return Err(ToolError::new(
            ToolErrorCode::InvalidArgs,
            "falta 'files' con al menos un archivo",
        ));
    }
    if raw_files.len() > 20 {
        return Err(ToolError::new(
            ToolErrorCode::InvalidArgs,
            "demasiados archivos (máx. 20)",
        ));
    }
    let mut files = Vec::new();
    for raw in &raw_files {
        files.push(relative_to(root, &validate_path(root, raw, true)?));
    }
    let mut argv: Vec<String> = Vec::new();
    if arg_bool(args, "compact").unwrap_or(true) {
        argv.push("-c".into());
    }
    if arg_bool(args, "raw").unwrap_or(false) {
        argv.push("-r".into());
    }
    if arg_bool(args, "slurp").unwrap_or(false) {
        argv.push("-s".into());
    }
    if arg_bool(args, "null_input").unwrap_or(false) {
        argv.push("-n".into());
    }
    argv.push("--".into());
    argv.push(filter.clone());
    argv.extend(files.iter().cloned());

    let (binary, output) = run_adapter("bjq", &["jq"], &argv, root, 20)?;
    let backend = backend_of(&binary);
    if output.code != Some(0) {
        return Err(ToolError::new(
            ToolErrorCode::InvalidArgs,
            format!("bjq falló: {}", stderr_text(&output)),
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let text = if stdout.trim().is_empty() {
        "(sin salida)".to_string()
    } else {
        stdout.trim_end().to_string()
    };
    Ok(text_output(
        text,
        backend,
        output.truncated,
        json!({"files": raw_files}),
    ))
}

/// `disk_usage` → `bdu --json`.
pub fn disk_usage(root: &Path, args: &Value) -> Result<ToolOutput, ToolError> {
    let raw_path = arg_str(args, "path").unwrap_or_else(|| ".".to_string());
    let path = validate_path(root, &raw_path, true)?;
    let top = arg_u64(args, "top").unwrap_or(20).clamp(1, 100);
    let mut argv: Vec<String> = vec!["--json".into(), "--top".into(), top.to_string()];
    if arg_bool(args, "by_ext").unwrap_or(false) {
        argv.push("--by-ext".into());
    }
    if arg_bool(args, "one_file_system").unwrap_or(false) {
        argv.push("-x".into());
    }
    if let Some(Value::Array(excludes)) = args.get("exclude") {
        for pattern in excludes.iter().filter_map(|v| v.as_str()) {
            argv.push("-E".into());
            argv.push(pattern.to_string());
        }
    }
    argv.push(relative_to(root, &path));

    let (binary, output) = run_adapter("bdu", &[], &argv, root, 60)?;
    let backend = backend_of(&binary);
    if output.code != Some(0) {
        return Err(ToolError::new(
            ToolErrorCode::ExecFailed,
            format!("bdu falló: {}", stderr_text(&output)),
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let raw: Value = serde_json::from_str(&stdout).map_err(|error| {
        ToolError::new(
            ToolErrorCode::ParseError,
            format!("JSON de bdu inválido: {error}"),
        )
    })?;
    let mut lines = vec![format!("Uso de disco en {raw_path}")];
    if let Some(total) = raw.get("total_bytes").and_then(|v| v.as_u64()) {
        lines.push(format!("Total: {total} bytes"));
    }
    for field in ["file_count", "dir_count", "error_count"] {
        if let Some(value) = raw.get(field).and_then(|v| v.as_u64()) {
            lines.push(format!("{field}: {value}"));
        }
    }
    if let Some(entries) = raw.get("top_files").and_then(|v| v.as_array()) {
        lines.push(format!("Mayores archivos (top {top}):"));
        for entry in entries {
            let path_text = entry.get("path").and_then(|v| v.as_str()).unwrap_or("?");
            let bytes = entry.get("bytes").and_then(|v| v.as_u64()).unwrap_or(0);
            lines.push(format!("  {bytes:>12}  {path_text}"));
        }
    }
    if let Some(entries) = raw.get("top_dirs").and_then(|v| v.as_array()) {
        if !entries.is_empty() {
            lines.push(format!("Mayores directorios (top {top}):"));
            for entry in entries {
                let path_text = entry.get("path").and_then(|v| v.as_str()).unwrap_or("?");
                let bytes = entry.get("bytes").and_then(|v| v.as_u64()).unwrap_or(0);
                lines.push(format!("  {bytes:>12}  {path_text}"));
            }
        }
    }
    Ok(text_output(
        lines.join("\n"),
        backend,
        false,
        json!({"raw": raw}),
    ))
}

/// `code_stats` → `blood-loc --json`.
pub fn code_stats(root: &Path, args: &Value) -> Result<ToolOutput, ToolError> {
    let raw_path = arg_str(args, "path").unwrap_or_else(|| ".".to_string());
    let path = validate_path(root, &raw_path, true)?;
    let sort = arg_str(args, "sort").unwrap_or_else(|| "code".to_string());
    let allowed = [
        "files", "lines", "code", "comments", "blanks", "bytes", "name",
    ];
    if !allowed.contains(&sort.as_str()) {
        return Err(ToolError::new(
            ToolErrorCode::InvalidArgs,
            "valor de 'sort' no válido",
        ));
    }
    let mut argv: Vec<String> = vec!["--json".into(), "--sort".into(), sort];
    if arg_bool(args, "hidden").unwrap_or(false) {
        argv.push("-H".into());
    }
    if arg_bool(args, "no_ignore").unwrap_or(false) {
        argv.push("--no-ignore".into());
    }
    if let Some(Value::Array(types)) = args.get("types") {
        for kind in types.iter().filter_map(|v| v.as_str()) {
            argv.push("-t".into());
            argv.push(kind.to_string());
        }
    }
    argv.push(relative_to(root, &path));

    let (binary, output) = run_adapter("blood-loc", &[], &argv, root, 60)?;
    let backend = backend_of(&binary);
    if output.code != Some(0) {
        return Err(ToolError::new(
            ToolErrorCode::ExecFailed,
            format!("blood-loc falló: {}", stderr_text(&output)),
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let raw: Value = serde_json::from_str(&stdout).map_err(|error| {
        ToolError::new(
            ToolErrorCode::ParseError,
            format!("JSON de blood-loc inválido: {error}"),
        )
    })?;
    let mut lines = vec!["Líneas por lenguaje:".to_string()];
    if let Some(total) = raw.get("total") {
        lines.push(format!(
            "TOTAL  files={} lines={} code={} comments={} blanks={}",
            total.get("files").and_then(|v| v.as_u64()).unwrap_or(0),
            total.get("lines").and_then(|v| v.as_u64()).unwrap_or(0),
            total.get("code").and_then(|v| v.as_u64()).unwrap_or(0),
            total.get("comments").and_then(|v| v.as_u64()).unwrap_or(0),
            total.get("blanks").and_then(|v| v.as_u64()).unwrap_or(0),
        ));
    }
    if let Some(languages) = raw.get("languages").and_then(|v| v.as_array()) {
        for lang in languages {
            lines.push(format!(
                "{}: files={} lines={} code={} comments={} blanks={}",
                lang.get("name").and_then(|v| v.as_str()).unwrap_or("?"),
                lang.get("files").and_then(|v| v.as_u64()).unwrap_or(0),
                lang.get("lines").and_then(|v| v.as_u64()).unwrap_or(0),
                lang.get("code").and_then(|v| v.as_u64()).unwrap_or(0),
                lang.get("comments").and_then(|v| v.as_u64()).unwrap_or(0),
                lang.get("blanks").and_then(|v| v.as_u64()).unwrap_or(0),
            ));
        }
    }
    Ok(text_output(
        lines.join("\n"),
        backend,
        false,
        json!({"raw": raw}),
    ))
}

/// `csv_query` (opt-in) → `bcsv`: subcomandos acotados de solo lectura.
pub fn csv_query(root: &Path, args: &Value) -> Result<ToolOutput, ToolError> {
    let raw_file = arg_str(args, "file")
        .ok_or_else(|| ToolError::new(ToolErrorCode::InvalidArgs, "falta 'file'"))?;
    let file = relative_to(root, &validate_path(root, &raw_file, true)?);
    let command = arg_str(args, "command").unwrap_or_else(|| "headers".to_string());
    let allowed = [
        "headers", "count", "stats", "select", "filter", "slice", "to-json", "to-tsv", "dump",
    ];
    if !allowed.contains(&command.as_str()) {
        return Err(ToolError::new(
            ToolErrorCode::InvalidArgs,
            format!("subcomando bcsv no permitido: {command}"),
        ));
    }
    let mut argv: Vec<String> = vec![command.clone()];
    match command.as_str() {
        "select" => {
            let columns = arg_str(args, "columns").ok_or_else(|| {
                ToolError::new(ToolErrorCode::InvalidArgs, "falta 'columns' para select")
            })?;
            argv.push(columns);
        }
        "stats" => {
            let column = arg_str(args, "column").ok_or_else(|| {
                ToolError::new(ToolErrorCode::InvalidArgs, "falta 'column' para stats")
            })?;
            argv.push(column);
        }
        "filter" => {
            for key in ["column", "op", "value"] {
                let value = arg_str(args, key).ok_or_else(|| {
                    ToolError::new(
                        ToolErrorCode::InvalidArgs,
                        format!("falta '{key}' para filter"),
                    )
                })?;
                argv.push(value);
            }
        }
        "slice" => {
            if let Some(start) = arg_u64(args, "start") {
                argv.push("--start".into());
                argv.push(start.to_string());
            }
            if let Some(len) = arg_u64(args, "len") {
                argv.push("--len".into());
                argv.push(len.to_string());
            }
        }
        _ => {}
    }
    argv.push(file);

    let (binary, output) = run_adapter("bcsv", &[], &argv, root, 30)?;
    let backend = backend_of(&binary);
    if output.code != Some(0) {
        return Err(ToolError::new(
            ToolErrorCode::InvalidArgs,
            format!("bcsv falló: {}", stderr_text(&output)),
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let text = if stdout.trim().is_empty() {
        "(sin salida)".to_string()
    } else {
        stdout.trim_end().to_string()
    };
    Ok(text_output(
        text,
        backend,
        output.truncated,
        json!({"command": command, "file": raw_file}),
    ))
}

/// `toml_query` (opt-in) → `btoml`: consulta de solo lectura; `key` opcional.
pub fn toml_query(root: &Path, args: &Value) -> Result<ToolOutput, ToolError> {
    let raw_file = arg_str(args, "file")
        .ok_or_else(|| ToolError::new(ToolErrorCode::InvalidArgs, "falta 'file'"))?;
    let file = relative_to(root, &validate_path(root, &raw_file, true)?);
    let mut argv: Vec<String> = Vec::new();
    if let Some(key) = arg_str(args, "key").filter(|key| !key.trim().is_empty()) {
        if key.len() > 256 {
            return Err(ToolError::new(
                ToolErrorCode::InvalidArgs,
                "'key' demasiado larga",
            ));
        }
        argv.push("--get".into());
        argv.push(key);
    }
    argv.push(file);

    let (binary, output) = run_adapter("btoml", &[], &argv, root, 20)?;
    let backend = backend_of(&binary);
    if output.code != Some(0) {
        return Err(ToolError::new(
            ToolErrorCode::InvalidArgs,
            format!("btoml falló: {}", stderr_text(&output)),
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let text = if stdout.trim().is_empty() {
        "(sin salida)".to_string()
    } else {
        stdout.trim_end().to_string()
    };
    Ok(text_output(
        text,
        backend,
        output.truncated,
        json!({"file": raw_file}),
    ))
}

/// `diff` → preferentemente `bdiff -u`; si no está, motor Rust (LCS).
pub fn file_diff(root: &Path, args: &Value) -> Result<ToolOutput, ToolError> {
    let raw_old = arg_str(args, "old_path")
        .or_else(|| arg_str(args, "a"))
        .ok_or_else(|| ToolError::new(ToolErrorCode::InvalidArgs, "falta 'old_path'"))?;
    let raw_new = arg_str(args, "new_path")
        .or_else(|| arg_str(args, "b"))
        .ok_or_else(|| ToolError::new(ToolErrorCode::InvalidArgs, "falta 'new_path'"))?;
    let old_path = validate_path(root, &raw_old, true)?;
    let new_path = validate_path(root, &raw_new, true)?;
    let old_text = std::fs::read_to_string(&old_path).map_err(|e| {
        ToolError::new(
            ToolErrorCode::InvalidArgs,
            format!("no se pudo leer {raw_old}: {e}"),
        )
    })?;
    let new_text = std::fs::read_to_string(&new_path).map_err(|e| {
        ToolError::new(
            ToolErrorCode::InvalidArgs,
            format!("no se pudo leer {raw_new}: {e}"),
        )
    })?;
    let old_rel = relative_to(root, &old_path);
    let new_rel = relative_to(root, &new_path);

    if let Ok((binary, output)) = run_adapter(
        "bdiff",
        &[],
        &[
            "-u".into(),
            "-L".into(),
            old_rel.clone(),
            "-L".into(),
            new_rel.clone(),
            old_rel.clone(),
            new_rel.clone(),
        ],
        root,
        20,
    ) {
        if output.code == Some(0) || output.code == Some(1) {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let text = if stdout.trim().is_empty() {
                "Sin diferencias.".to_string()
            } else {
                stdout.trim_end().to_string()
            };
            return Ok(text_output(
                text,
                backend_of(&binary),
                output.truncated,
                json!({"changed": output.code == Some(1)}),
            ));
        }
    }

    let unified = crate::diff::unified_diff(&old_text, &new_text, &old_rel, &new_rel, 3);
    let changed = !unified.is_empty();
    let text = if changed {
        unified
    } else {
        "Sin diferencias.".to_string()
    };
    Ok(text_output(
        text,
        "rust:diff".to_string(),
        false,
        json!({"changed": changed, "summary": crate::diff::diff_summary(&old_text, &new_text)}),
    ))
}
