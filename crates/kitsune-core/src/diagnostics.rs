//! Auto-diagnóstico tras editar: ejecuta una verificación rápida y acotada en
//! el workspace (`cargo check` para Rust/Slint y `blood check` para módulos
//! Blood) y devuelve un resumen compacto para adjuntar al resultado de la
//! herramienta de edición.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// ¿La extensión del archivo admite auto-diagnóstico?
pub fn is_diagnosable(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| ext.to_ascii_lowercase())
            .as_deref(),
        Some("rs") | Some("slint") | Some("blood")
    )
}

struct CommandResult {
    success: bool,
    text: String,
}

/// ¿La variable de entorno parece contener un secreto?
fn is_secret_env_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    ["KEY", "TOKEN", "SECRET", "PASSWORD", "CREDENTIAL", "COOKIE"]
        .iter()
        .any(|needle| upper.contains(needle))
}

fn apply_sanitized_env(command: &mut Command) {
    command.env_clear();
    for (key, value) in std::env::vars_os() {
        let Some(key_text) = key.to_str() else {
            continue;
        };
        if is_secret_env_key(key_text) {
            continue;
        }
        command.env(&key, &value);
    }
}

fn run_with_timeout(
    program: &str,
    args: &[String],
    cwd: &Path,
    timeout: Duration,
) -> Option<CommandResult> {
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    apply_sanitized_env(&mut command);
    let mut child = command.spawn().ok()?;
    let sandbox =
        crate::sandbox::ProcessSandbox::attach(&child, crate::sandbox::SandboxLimits::from_env());
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let read_stdout = std::thread::spawn(move || {
        let mut buffer = String::new();
        if let Some(mut pipe) = stdout {
            let _ = pipe.read_to_string(&mut buffer);
        }
        buffer
    });
    let read_stderr = std::thread::spawn(move || {
        let mut buffer = String::new();
        if let Some(mut pipe) = stderr {
            let _ = pipe.read_to_string(&mut buffer);
        }
        buffer
    });
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if started.elapsed() > timeout {
                    match &sandbox {
                        Some(sandbox) => sandbox.terminate(),
                        None => {
                            let _ = child.kill();
                        }
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = read_stdout.join();
                    let _ = read_stderr.join();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(40));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = read_stdout.join();
                let _ = read_stderr.join();
                return None;
            }
        }
    };
    let out = read_stdout.join().unwrap_or_default();
    let err = read_stderr.join().unwrap_or_default();
    drop(sandbox);
    let mut text = String::new();
    if !out.trim().is_empty() {
        text.push_str(out.trim());
    }
    if !err.trim().is_empty() {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(err.trim());
    }
    Some(CommandResult {
        success: status.success(),
        text,
    })
}

fn find_cargo_root(start: &Path, file: &Path) -> PathBuf {
    let mut current = file.parent().unwrap_or(start).to_path_buf();
    loop {
        if current.join("Cargo.toml").is_file() {
            return current;
        }
        if current == start {
            break;
        }
        match current.parent() {
            Some(parent) if parent != current => current = parent.to_path_buf(),
            _ => break,
        }
        if !current.starts_with(start) {
            break;
        }
    }
    start.to_path_buf()
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        let mut short: String = text.chars().take(max).collect();
        short.push('…');
        short
    }
}

/// Ejecuta la verificación rápida del archivo editado. Devuelve `None` si no
/// hay diagnósticos o si la herramienta no está disponible / agota el tiempo.
pub fn diagnose_after_edit(root: &Path, raw_path: &str) -> Option<String> {
    if std::env::var("KITSUNE_NO_AUTO_DIAGNOSTICS").is_ok() {
        return None;
    }
    let raw_path = raw_path.trim();
    if raw_path.is_empty() {
        return None;
    }
    let path = if Path::new(raw_path).is_absolute() {
        PathBuf::from(raw_path)
    } else {
        root.join(raw_path)
    };
    let ext = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "blood" => {
            let result = run_with_timeout(
                "blood",
                &["check".to_string(), path.to_string_lossy().to_string()],
                root,
                Duration::from_secs(6),
            )?;
            let text = result.text.trim();
            if text.is_empty() && result.success {
                return None;
            }
            let body = if text.is_empty() {
                "blood check terminó con error sin salida".to_string()
            } else {
                truncate_chars(text, 1400)
            };
            Some(format!("blood check:\n{body}"))
        }
        "rs" | "slint" => {
            let cwd = find_cargo_root(root, &path);
            if !cwd.join("Cargo.toml").is_file() {
                return None;
            }
            let result = run_with_timeout(
                "cargo",
                &[
                    "check".to_string(),
                    "--quiet".to_string(),
                    "--message-format=short".to_string(),
                ],
                &cwd,
                Duration::from_secs(12),
            )?;
            if result.success {
                return None;
            }
            let file_name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("");
            let rel = path
                .strip_prefix(&cwd)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            let interesting: Vec<String> = result
                .text
                .lines()
                .filter(|line| {
                    let lower = line.to_ascii_lowercase();
                    lower.contains("error")
                        || line.contains(&rel)
                        || (!file_name.is_empty() && line.contains(file_name))
                })
                .take(14)
                .map(|line| truncate_chars(line.trim(), 200))
                .collect();
            if interesting.is_empty() {
                return Some(format!(
                    "cargo check falló:\n{}",
                    truncate_chars(result.text.trim(), 1000)
                ));
            }
            Some(format!("cargo check:\n{}", interesting.join("\n")))
        }
        _ => None,
    }
}

/// Adjunta los diagnósticos al texto de una salida de herramienta.
pub fn append_diagnostics(text: &mut String, diagnostics: Option<&str>) {
    let Some(diag) = diagnostics.map(str::trim).filter(|text| !text.is_empty()) else {
        return;
    };
    if !text.is_empty() {
        text.push_str("\n\n");
    }
    text.push_str("<diagnostics>\n");
    text.push_str(diag);
    text.push_str("\n</diagnostics>");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detecta_extensiones_diagnosticables() {
        assert!(is_diagnosable(Path::new("src/main.rs")));
        assert!(is_diagnosable(Path::new("ui/app.slint")));
        assert!(is_diagnosable(Path::new("blood/harness.blood")));
        assert!(!is_diagnosable(Path::new("README.md")));
    }

    #[test]
    fn adjunta_diagnostico_solo_si_existe() {
        let mut text = "ok".to_string();
        append_diagnostics(&mut text, None);
        assert_eq!(text, "ok");
        append_diagnostics(&mut text, Some("error[E0425]: falta x"));
        assert!(text.contains("<diagnostics>"));
        assert!(text.contains("E0425"));
    }

    #[test]
    fn filtra_variables_de_entorno_secretas() {
        assert!(is_secret_env_key("OPENAI_API_KEY"));
        assert!(is_secret_env_key("NVIDIA_API_KEY"));
        assert!(is_secret_env_key("GITHUB_TOKEN"));
        assert!(is_secret_env_key("AWS_SECRET_ACCESS_KEY"));
        assert!(is_secret_env_key("db_password"));
        assert!(!is_secret_env_key("PATH"));
        assert!(!is_secret_env_key("CARGO_HOME"));
        assert!(!is_secret_env_key("RUSTUP_HOME"));
    }

    #[test]
    fn ignora_rutas_vacias_y_no_diagnosticables() {
        let root = std::env::temp_dir();
        assert_eq!(diagnose_after_edit(&root, ""), None);
        assert_eq!(diagnose_after_edit(&root, "notas.txt"), None);
    }
}
