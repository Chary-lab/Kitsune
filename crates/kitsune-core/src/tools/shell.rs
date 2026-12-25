//! Construcción de entorno saneado y ejecución de shell para el agente.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use serde_json::Value;

use crate::tools::process::{run_streaming, ProcessOutput, RunOptions};
use crate::tools::resolve::find_in_path;
use crate::tools::{binary_search_dirs, platform_key, ToolError, ToolErrorCode};

const ALLOWED_ENV: &[&str] = &[
    "PATH",
    "PATHEXT",
    "SYSTEMROOT",
    "COMSPEC",
    "TEMP",
    "TMP",
    "USERPROFILE",
    "HOME",
    "APPDATA",
    "LOCALAPPDATA",
    "NUMBER_OF_PROCESSORS",
    "PROCESSOR_ARCHITECTURE",
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    "PROGRAMDATA",
    "WINDIR",
    "LANG",
    "LC_ALL",
    "TERM",
    "SHELL",
];

/// Entorno permitido, sin claves ni tokens, con `PATH` preparado.
pub fn sanitized_env(
    shims_dir: &Path,
    extra_dirs: &[std::path::PathBuf],
    extra_env: &HashMap<String, String>,
) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = Vec::new();
    let mut base_path: Option<String> = None;
    for (key, value) in std::env::vars_os() {
        let (Some(key), Some(value)) = (key.to_str(), value.to_str()) else {
            continue;
        };
        let upper = key.to_ascii_uppercase();
        if upper == "PATH" {
            base_path = Some(value.to_string());
            continue;
        }
        if ALLOWED_ENV.contains(&upper.as_str()) {
            env.push((key.to_string(), value.to_string()));
        }
    }
    env.push((
        "PATH".to_string(),
        crate::tools::shims::build_path(shims_dir, extra_dirs, base_path.as_deref()),
    ));
    for (key, value) in extra_env {
        let upper = key.to_ascii_uppercase();
        if upper.contains("KEY")
            || upper.contains("TOKEN")
            || upper.contains("SECRET")
            || upper.contains("PASSWORD")
        {
            continue;
        }
        if !ALLOWED_ENV.contains(&upper.as_str()) && upper != "PATH" {
            continue;
        }
        env.retain(|(existing, _)| existing.to_ascii_uppercase() != upper);
        env.push((key.clone(), value.clone()));
    }
    env
}

/// Directorios que contienen los binarios Blood empaquetados.
pub fn blood_binary_dirs() -> Vec<std::path::PathBuf> {
    binary_search_dirs(platform_key())
}

/// Entorno saneado por defecto para herramientas Blood: sin claves ni tokens,
/// con `PATH` preparado para los shims y binarios empaquetados.
pub fn sanitized_tool_env() -> Vec<(String, String)> {
    sanitized_env(
        &crate::Paths::from_env().shims_dir(),
        &blood_binary_dirs(),
        &HashMap::new(),
    )
}

/// Programa y argumentos para ejecutar `command` con la shell del sistema.
pub fn shell_program(command: &str) -> (String, Vec<String>) {
    if cfg!(windows) {
        let pwsh = find_in_path("pwsh").or_else(|| find_in_path("powershell"));
        let shell = pwsh
            .map(|path| path.to_string_lossy().to_string())
            .unwrap_or_else(|| "powershell.exe".to_string());
        (
            shell,
            vec![
                "-NoLogo".to_string(),
                "-NoProfile".to_string(),
                "-NonInteractive".to_string(),
                "-Command".to_string(),
                command.to_string(),
            ],
        )
    } else {
        let shell = if find_in_path("bash").is_some() {
            "bash"
        } else {
            "/bin/sh"
        };
        (shell.into(), vec!["-lc".to_string(), command.to_string()])
    }
}

/// Ejecuta un comando con la shell del sistema y entorno saneado.
pub fn run_shell(
    command: &str,
    cwd: &Path,
    shims_dir: &Path,
    timeout_ms: u64,
    extra_env: &HashMap<String, String>,
) -> Result<ProcessOutput, ToolError> {
    run_shell_streaming(
        command,
        cwd,
        shims_dir,
        timeout_ms,
        extra_env,
        &mut |_, _| {},
    )
}

/// Como `run_shell`, reenviando cada trozo de stdout/stderr al callback.
pub fn run_shell_streaming(
    command: &str,
    cwd: &Path,
    shims_dir: &Path,
    timeout_ms: u64,
    extra_env: &HashMap<String, String>,
    on_output: &mut dyn FnMut(bool, &str),
) -> Result<ProcessOutput, ToolError> {
    let env = sanitized_env(shims_dir, &blood_binary_dirs(), extra_env);
    let (program, args) = shell_program(command);
    let opts = RunOptions {
        cwd: Some(cwd.to_path_buf()),
        env,
        timeout: Some(Duration::from_millis(timeout_ms)),
        max_bytes: 65_536,
        stdin: None,
    };
    run_streaming(Path::new(&program), &args, &opts, on_output).map_err(|error| {
        ToolError::new(
            ToolErrorCode::ExecFailed,
            format!("no se pudo iniciar la shell: {error}"),
        )
    })
}

/// Lanza un comando de shell en segundo plano con entorno saneado.
pub fn start_shell_background(
    command: &str,
    cwd: &Path,
    shims_dir: &Path,
    extra_env: &HashMap<String, String>,
) -> Result<String, ToolError> {
    let env = sanitized_env(shims_dir, &blood_binary_dirs(), extra_env);
    let (program, args) = shell_program(command);
    let opts = RunOptions {
        cwd: Some(cwd.to_path_buf()),
        env,
        timeout: None,
        max_bytes: 1024 * 1024,
        stdin: None,
    };
    crate::tools::process::start_background(Path::new(&program), &args, &opts, command).map_err(
        |error| {
            ToolError::new(
                ToolErrorCode::ExecFailed,
                format!("no se pudo iniciar la shell en segundo plano: {error}"),
            )
        },
    )
}

/// Extrae `env` del esquema de la herramienta `shell`.
pub fn parse_env(value: Option<&Value>) -> HashMap<String, String> {
    let mut map = HashMap::new();
    if let Some(Value::Object(obj)) = value {
        for (key, val) in obj {
            if let Some(text) = val.as_str() {
                map.insert(key.clone(), text.to_string());
            }
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entorno_saneado_descarta_secretos_y_respeta_whitelist() {
        let mut extra = HashMap::new();
        extra.insert("OPENAI_API_KEY".to_string(), "sk-secreta".to_string());
        extra.insert("LANG".to_string(), "es_ES.UTF-8".to_string());
        extra.insert("RANDOM_VAR".to_string(), "no".to_string());
        let env = sanitized_env(
            std::path::Path::new("shims"),
            &[std::path::PathBuf::from("bloodbin")],
            &extra,
        );
        let has = |key: &str| {
            env.iter()
                .any(|(existing, _)| existing.eq_ignore_ascii_case(key))
        };
        assert!(!has("OPENAI_API_KEY"));
        assert!(!has("RANDOM_VAR"));
        assert!(env
            .iter()
            .any(|(key, value)| key == "LANG" && value == "es_ES.UTF-8"));
        let path = env
            .iter()
            .find(|(key, _)| key == "PATH")
            .map(|(_, value)| value.clone())
            .expect("PATH saneado");
        assert!(path.contains("shims"));
        assert!(path.contains("bloodbin"));
    }
}
