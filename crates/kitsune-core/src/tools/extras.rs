//! Integraciones opcionales de la suite Blood (H5): vista previa con `bbat`,
//! filtro difuso con `bfzf` y exportación Markdown/HTML con `bmd`.
//!
//! Todas degradan a una implementación Rust mínima si el binario no está.

use std::path::Path;
use std::time::Duration;

use crate::tools::args::truncate_text;
use crate::tools::fs::{relative_to, validate_path};
use crate::tools::process::{run, ProcessOutput, RunOptions};
use crate::tools::resolve::resolve_binary;
use crate::tools::{ToolError, ToolErrorCode};

fn run_with_stdin(
    key: &str,
    system: &[&str],
    argv: &[String],
    stdin: Option<Vec<u8>>,
    timeout_secs: u64,
) -> Result<Option<ProcessOutput>, ToolError> {
    let Some(binary) = resolve_binary(key, system) else {
        return Ok(None);
    };
    let opts = RunOptions {
        cwd: None,
        env: crate::tools::shell::sanitized_tool_env(),
        timeout: Some(Duration::from_secs(timeout_secs)),
        max_bytes: 2 * 1024 * 1024,
        stdin,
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
    Ok(Some(output))
}

/// Vista previa de un archivo del workspace con `bbat` (o texto plano).
/// `range` es `(inicio, fin)` 1-based inclusivo opcional.
pub fn preview_file(
    root: &Path,
    raw_path: &str,
    range: Option<(u32, u32)>,
) -> Result<(String, String), ToolError> {
    let path = validate_path(root, raw_path, true)?;
    if !path.is_file() {
        return Err(ToolError::new(
            ToolErrorCode::InvalidArgs,
            format!("no es un archivo: {raw_path}"),
        ));
    }
    let normalized_range = range.map(|(start, end)| {
        let start = start.max(1);
        (start, end.max(start))
    });
    let mut argv: Vec<String> = vec![
        "--color=never".into(),
        "--decorations=never".into(),
        "--paging=never".into(),
    ];
    if let Some((start, end)) = normalized_range {
        argv.push("-r".into());
        argv.push(format!("{start}:{end}"));
    }
    argv.push("--".into());
    argv.push(relative_to(root, &path));
    let opts = RunOptions {
        cwd: Some(root.to_path_buf()),
        env: crate::tools::shell::sanitized_tool_env(),
        timeout: Some(Duration::from_secs(15)),
        max_bytes: 1024 * 1024,
        stdin: None,
    };
    if let Some(binary) = resolve_binary("bbat", &["bat"]) {
        if let Ok(output) = run(&binary.path, &argv, &opts) {
            if output.code == Some(0) {
                let backend = format!("{}:{}", binary.origin.as_str(), binary.key);
                let text = String::from_utf8_lossy(&output.stdout)
                    .trim_end()
                    .to_string();
                let (text, _) = truncate_text(&text, 65_536);
                return Ok((text, backend));
            }
        }
    }
    // Fallback Rust: texto plano con números de línea.
    let raw = std::fs::read_to_string(&path).map_err(|e| {
        ToolError::new(
            ToolErrorCode::NotFound,
            format!("no se pudo leer {raw_path}: {e}"),
        )
    })?;
    let (start, end) = normalized_range.unwrap_or((1, u32::MAX));
    let mut lines = Vec::new();
    for (index, line) in raw.lines().enumerate() {
        let number = index as u32 + 1;
        if number >= start && number <= end {
            lines.push(format!("{number:>6}\t{line}"));
        }
    }
    let (text, _) = truncate_text(&lines.join("\n"), 65_536);
    Ok((text, "rust:preview".to_string()))
}

/// Filtro difuso con `bfzf`; fallback a subcadena sin distinguir mayúsculas.
pub fn fuzzy_filter(query: &str, candidates: &[String], limit: usize) -> Vec<String> {
    let limit = limit.max(1);
    let argv: Vec<String> = vec![
        "--color=never".into(),
        "-i".into(),
        "--limit".into(),
        limit.to_string(),
        "--query".into(),
        query.to_string(),
    ];
    let stdin = candidates.join("\n").into_bytes();
    if let Ok(Some(output)) = run_with_stdin("bfzf", &[], &argv, Some(stdin.clone()), 10) {
        if output.code == Some(0) {
            let lines: Vec<String> = String::from_utf8_lossy(&output.stdout)
                .lines()
                .filter(|line| !line.trim().is_empty())
                .map(|line| line.to_string())
                .collect();
            if !lines.is_empty() || candidates.is_empty() {
                return lines;
            }
        }
    }
    let needle = query.to_lowercase();
    candidates
        .iter()
        .filter(|candidate| candidate.to_lowercase().contains(&needle))
        .take(limit)
        .cloned()
        .collect()
}

/// Renderiza Markdown a HTML (o ANSI) con `bmd`; fallback: HTML mínimo.
pub fn render_markdown(markdown: &str, html: bool) -> (String, String) {
    let argv: Vec<String> = if html {
        vec!["--html".into()]
    } else {
        vec!["--ansi".into()]
    };
    if let Ok(Some(output)) =
        run_with_stdin("bmd", &[], &argv, Some(markdown.as_bytes().to_vec()), 15)
    {
        if output.code == Some(0) {
            let text = String::from_utf8_lossy(&output.stdout).to_string();
            if !text.trim().is_empty() {
                return (text, "blood:bmd".to_string());
            }
        }
    }
    if html {
        let mut out = String::from("<pre>");
        for line in markdown.lines() {
            out.push_str(&escape_html(line));
            out.push('\n');
        }
        out.push_str("</pre>\n");
        (out, "rust:markdown".to_string())
    } else {
        (markdown.to_string(), "rust:markdown".to_string())
    }
}

fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kitsune-v2-extras-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn preview_rango_y_escape() {
        let root = temp_root("preview");
        std::fs::write(root.join("a.txt"), "uno\ndos\ntres\n").unwrap();
        let (text, _backend) = preview_file(&root, "a.txt", Some((2, 3))).unwrap();
        assert!(text.contains("dos"));
        assert!(text.contains("tres"));
        assert!(!text.contains("uno\n") && !text.starts_with("     1\t"));
        assert!(preview_file(&root, "../fuera.txt", None).is_err());
        // Un rango 0:0 se normaliza a 1:1 en la ruta bbat y en el fallback.
        let (first, _) = preview_file(&root, "a.txt", Some((0, 0))).unwrap();
        assert!(first.contains("uno"));
        assert!(!first.contains("dos"));
        let (inverted, _) = preview_file(&root, "a.txt", Some((0, 1))).unwrap();
        assert!(inverted.contains("uno"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn filtro_difuso_y_markdown() {
        let candidates = vec![
            "src/main.rs".to_string(),
            "src/lib.rs".to_string(),
            "README.md".to_string(),
        ];
        let result = fuzzy_filter("main", &candidates, 5);
        assert_eq!(result, vec!["src/main.rs".to_string()]);
        assert!(fuzzy_filter("zzz", &candidates, 5).is_empty());
        let (html, _) = render_markdown("# Hola\n\nTexto <b>", true);
        assert!(html.contains("Hola"));
        let (ansi, _) = render_markdown("# Hola\n", false);
        assert!(ansi.contains("Hola"));
    }
}
