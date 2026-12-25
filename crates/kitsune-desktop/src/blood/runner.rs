//! Ejecución nativa de herramientas: binarios Blood (`bgrep`, `bfd`, `bjq`,
//! `blood map/check/test/run`), utilidades de archivo y shell, con timeout,
//! cancelación, entorno saneado y fallback seguro en Rust puro.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_channel::Sender;
use regex::RegexBuilder;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

use crate::agent::events::{AgentEvent, DiffInfo, OutputStream};
use crate::blood::compressor::{CompressedOutput, compress_tool_output};

pub type CancelFlag = Arc<AtomicBool>;

const MAX_CAPTURE_BYTES: usize = 512 * 1024;
const MAX_EMITTED_LINES: usize = 600;
/// Límite prudente para `powershell.exe -EncodedCommand` (el límite de
/// CreateProcess en Windows es ~32767 caracteres en toda la línea de comandos).
const MAX_ENCODED_COMMAND_LEN: usize = 30_000;

#[derive(Clone)]
pub struct OutputEmitter {
    tx: Sender<AgentEvent>,
    pub call_id: String,
}

impl OutputEmitter {
    pub fn new(tx: Sender<AgentEvent>, call_id: impl Into<String>) -> Self {
        Self {
            tx,
            call_id: call_id.into(),
        }
    }

    fn emit(&self, stream: OutputStream, delta: String) {
        let _ = self.tx.try_send(AgentEvent::ToolOutput {
            call_id: self.call_id.clone(),
            stream,
            delta,
        });
    }
}

#[derive(Clone, Debug)]
pub struct Runner {
    pub workspace: PathBuf,
    root_canon: PathBuf,
    pub state_dir: PathBuf,
    pub blood_bin: Option<PathBuf>,
    pub bgrep: Option<PathBuf>,
    pub bfd: Option<PathBuf>,
    pub bjq: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub struct FileSnapshot {
    pub path: String,
    pub existed: bool,
    pub before: String,
}

#[derive(Clone, Debug)]
pub struct ToolExecution {
    pub is_error: bool,
    pub duration_us: u64,
    pub raw_bytes: usize,
    pub compressed: CompressedOutput,
    pub diff: Option<DiffInfo>,
    pub verify_passed: Option<bool>,
    pub cancelled: bool,
    pub snapshot: Option<FileSnapshot>,
}

struct ProcessOutput {
    stdout: String,
    stderr: String,
    exit_code: Option<i32>,
    duration_us: u64,
    cancelled: bool,
    timed_out: bool,
    spawn_error: Option<String>,
    /// true si alguna transmisión se cortó en MAX_CAPTURE_BYTES (el crudo
    /// completo ya no está disponible). Default false para no tocar sitios
    /// de construcción existentes más allá de run_process.
    truncated: bool,
}

impl ProcessOutput {
    fn ok(&self) -> bool {
        self.spawn_error.is_none()
            && !self.cancelled
            && !self.timed_out
            && self.exit_code == Some(0)
    }

    fn combined(&self) -> String {
        let mut out = String::new();
        if let Some(err) = &self.spawn_error {
            out.push_str(err);
            return out;
        }
        if !self.stdout.trim().is_empty() {
            out.push_str(&self.stdout);
            if !out.ends_with('\n') {
                out.push('\n');
            }
        }
        if !self.stderr.trim().is_empty() {
            out.push_str(&self.stderr);
        }
        if self.truncated {
            out.push_str(&format!(
                "\n[aviso: salida truncada a {} KB; el crudo completo no está disponible]",
                MAX_CAPTURE_BYTES / 1024
            ));
        }
        if self.cancelled {
            out.push_str("\n[proceso cancelado por el usuario]");
        } else if self.timed_out {
            out.push_str("\n[timeout: proceso terminado]");
        }
        out
    }
}

#[derive(Debug)]
struct HandlerOutcome {
    text: String,
    is_error: bool,
    diff: Option<DiffInfo>,
    verify_passed: Option<bool>,
    duration_us: u64,
    cancelled: bool,
}

impl Runner {
    pub fn new(workspace: PathBuf, state_dir: PathBuf) -> Self {
        let workspace = if workspace.is_dir() {
            workspace
        } else {
            std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
        };
        let resolved = cached_resolution(&workspace);
        Self {
            workspace,
            root_canon: resolved.root_canon,
            state_dir,
            blood_bin: resolved.blood_bin,
            bgrep: resolved.bgrep,
            bfd: resolved.bfd,
            bjq: resolved.bjq,
        }
    }

    pub fn artifact_dir(&self, session_id: &str) -> PathBuf {
        self.state_dir.join("artifacts").join(session_id)
    }

    pub fn relative_display(&self, path: &Path) -> String {
        path.strip_prefix(&self.root_canon)
            .or_else(|_| path.strip_prefix(&self.workspace))
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/")
    }

    /// Resuelve una ruta dentro del workspace (sin escapes por `..`, rutas
    /// absolutas externas ni symlinks que salgan del workspace).
    pub fn resolve_path(&self, raw: &str) -> Result<PathBuf, String> {
        let raw = raw.trim();
        if raw.is_empty() {
            return Err("ruta vacía".to_string());
        }
        let input = Path::new(raw);
        let candidate = if input.is_absolute() {
            input.to_path_buf()
        } else {
            self.root_canon.join(input)
        };
        let normalized = normalize_lexical(&candidate);
        // Encontrar el ancestro existente más cercano (incluye symlinks
        // colgantes, que `Path::exists` ocultaría).
        let mut existing = normalized.clone();
        let mut suffix: Vec<OsString> = Vec::new();
        loop {
            if std::fs::symlink_metadata(&existing).is_ok() {
                break;
            }
            let Some(name) = existing.file_name().map(|n| n.to_os_string()) else {
                return Err(format!("ruta fuera del workspace: {raw}"));
            };
            suffix.push(name);
            let Some(parent) = existing.parent() else {
                return Err(format!("ruta fuera del workspace: {raw}"));
            };
            if parent == existing {
                return Err(format!("ruta inválida: {raw}"));
            }
            existing = parent.to_path_buf();
        }
        let mut base = std::fs::canonicalize(&existing)
            .map_err(|e| format!("no se pudo resolver '{raw}': {e}"))?;
        for part in suffix.iter().rev() {
            base.push(part);
        }
        let final_path = normalize_lexical(&base);
        if !final_path.starts_with(&self.root_canon) {
            return Err(format!(
                "ruta fuera del workspace: {raw} (permitido solo dentro de {})",
                self.workspace.display()
            ));
        }
        // Verificar componentes symlink restantes (también symlinks colgantes).
        let rel = final_path.strip_prefix(&self.root_canon).map_err(|_| {
            format!(
                "ruta fuera del workspace: {raw} (permitido solo dentro de {})",
                self.workspace.display()
            )
        })?;
        let mut probe = self.root_canon.clone();
        for component in rel.components() {
            if let Component::Normal(part) = component {
                probe.push(part);
                if let Ok(meta) = std::fs::symlink_metadata(&probe)
                    && meta.file_type().is_symlink()
                {
                    match std::fs::canonicalize(&probe) {
                        Ok(target) if target.starts_with(&self.root_canon) => {}
                        _ => {
                            return Err(format!(
                                "ruta con symlink fuera del workspace o inválido: {raw}"
                            ));
                        }
                    }
                }
            }
        }
        Ok(final_path)
    }

    fn is_protected_write(&self, path: &Path) -> Option<&'static str> {
        let Ok(rel) = path.strip_prefix(&self.root_canon) else {
            return Some("escritura fuera del workspace protegida");
        };
        let rel_text = rel
            .to_string_lossy()
            .replace('\\', "/")
            .to_ascii_lowercase();
        if rel_text.contains("permissions-audit") {
            return Some("archivo de auditoría protegido");
        }
        for comp in rel.components() {
            if let Component::Normal(part) = comp {
                let lower = part.to_string_lossy().to_ascii_lowercase();
                if lower == ".git" {
                    return Some("escritura en .git protegida");
                }
                if lower == ".kitsune" {
                    return Some("escritura en .kitsune protegida");
                }
            }
        }
        None
    }

    /// Descripción corta del comando para la píldora de la UI y los logs.
    pub fn describe_command(&self, tool: &str, args: &Value) -> String {
        let s = |k: &str| arg_str(args, k).unwrap_or("").to_string();
        let short = |text: &str, max: usize| -> String {
            let mut out: String = text.chars().take(max).collect();
            if text.chars().count() > max {
                out.push('…');
            }
            out
        };
        match tool {
            "blood_map" => {
                let mut cmd = String::from("blood map");
                if let Some(path) = arg_str(args, "path") {
                    cmd.push(' ');
                    cmd.push_str(path);
                }
                if let Some(q) = arg_str(args, "query") {
                    cmd.push_str(&format!(" --query {q}"));
                }
                cmd
            }
            "blood_grep" => {
                let pattern = short(&s("pattern"), 60);
                let mut cmd = format!("bgrep \"{pattern}\"");
                if let Some(path) = arg_str(args, "path") {
                    cmd.push(' ');
                    cmd.push_str(path);
                }
                cmd
            }
            "blood_find" => {
                let glob = s("glob");
                if glob.is_empty() {
                    "bfd".to_string()
                } else {
                    format!("bfd {glob}")
                }
            }
            "blood_json" => format!("bjq {} {}", s("query"), s("file")),
            "read_file" => {
                let start = arg_u64(args, "start_line").unwrap_or(1);
                let end = arg_u64(args, "end_line").unwrap_or(start + 249);
                format!("read_file {}:{}-{}", s("path"), start, end)
            }
            "edit_file" => format!("edit_file {}", s("path")),
            "write_file" => format!("write_file {}", s("path")),
            "create_project" => format!("create_project {}", arg_str(args, "name").unwrap_or("?")),
            "exec_shell" => format!("$ {}", short(&s("command"), 90)),
            "spawn_subagent" => {
                let count = args
                    .get("tasks")
                    .and_then(|v| v.as_array())
                    .map(|a| a.len())
                    .unwrap_or(0);
                let role = arg_str(args, "agent")
                    .or_else(|| arg_str(args, "role"))
                    .unwrap_or("explorer");
                if count > 0 {
                    format!("spawn_subagent ×{count} · {role}")
                } else {
                    format!("spawn_subagent · {role}")
                }
            }
            "blood_verify" => {
                let mode = arg_str(args, "mode").unwrap_or("check");
                let lang = arg_str(args, "lang").unwrap_or("auto");
                format!("blood_verify {lang}:{mode}")
            }
            "blood_run" => format!("blood run {}", s("file")),
            "skill" => {
                let action = arg_str(args, "action").unwrap_or("list");
                let name = s("name");
                if name.is_empty() {
                    format!("skill {action}")
                } else {
                    format!("skill {action} {name}")
                }
            }
            "memory" => {
                let action = arg_str(args, "action").unwrap_or("list");
                let scope = arg_str(args, "scope").unwrap_or("proyecto");
                match action {
                    "add" | "forget" => format!("memory {action} {scope}"),
                    _ => format!("memory {action}"),
                }
            }
            "propose_learning" => format!("propose_learning {} {}", s("kind"), s("name"))
                .trim_end()
                .to_string(),
            other => other.to_string(),
        }
    }

    pub async fn execute(
        &self,
        session_id: &str,
        call_id: &str,
        tool: &str,
        args: &Value,
        cancel: &CancelFlag,
        emitter: Option<OutputEmitter>,
    ) -> ToolExecution {
        let started = Instant::now();
        // Snapshot ligero antes de modificar: permite Rewind por turno en la UI.
        let snapshot = if matches!(tool, "edit_file" | "write_file") {
            arg_str(args, "path")
                .and_then(|raw| self.resolve_path(raw).ok())
                .map(|p| {
                    let existed = p.is_file();
                    let before = if existed {
                        std::fs::read_to_string(&p).unwrap_or_default()
                    } else {
                        String::new()
                    };
                    FileSnapshot {
                        path: self.relative_display(&p),
                        existed,
                        before,
                    }
                })
        } else {
            None
        };
        let outcome = match tool {
            "blood_map" => self.run_blood_map(args, cancel, emitter.as_ref()).await,
            "blood_grep" => self.run_blood_grep(args, cancel, emitter.as_ref()).await,
            "blood_find" => self.run_blood_find(args, cancel, emitter.as_ref()).await,
            "blood_json" => self.run_blood_json(args, cancel, emitter.as_ref()).await,
            "read_file" => self.run_read_file(args),
            "edit_file" => self.run_edit_file(args),
            "write_file" => self.run_write_file(args),
            "create_project" => self.run_create_project(args),
            "exec_shell" => self.run_shell(args, cancel, emitter.as_ref()).await,
            "process_list" => self.run_process_list(args),
            "process_kill" => self.run_process_kill(args),
            "blood_verify" => self.run_blood_verify(args, cancel, emitter.as_ref()).await,
            "blood_run" => self.run_blood_run(args, cancel, emitter.as_ref()).await,
            "web_search" => self.run_web_search(args, cancel).await,
            "web_fetch" => self.run_web_fetch(args, cancel).await,
            "skill" => self.run_skill(args),
            "memory" => self.run_memory(args),
            "propose_learning" => self.run_propose_learning(args),
            other => Err(format!("herramienta desconocida: {other}")),
        };
        let (text, is_error, diff, verify_passed, cancelled, duration_us) = match outcome {
            Ok(o) => {
                let measured = started.elapsed().as_micros() as u64;
                (
                    o.text,
                    o.is_error,
                    o.diff,
                    o.verify_passed,
                    o.cancelled,
                    if o.duration_us == 0 {
                        measured.max(1)
                    } else {
                        o.duration_us
                    },
                )
            }
            Err(message) => (
                message,
                true,
                None,
                None,
                false,
                started.elapsed().as_micros().max(1) as u64,
            ),
        };
        let artifact_dir = self.artifact_dir(session_id);
        let compressed = compress_tool_output(tool, &text, is_error, &artifact_dir, call_id);
        if cancelled {
            // Añadir nota explícita sin volver a comprimir.
        }
        let snapshot = if is_error { None } else { snapshot };
        ToolExecution {
            is_error,
            duration_us,
            raw_bytes: compressed.raw_bytes,
            compressed,
            diff,
            verify_passed,
            cancelled,
            snapshot,
        }
    }

    async fn run_blood_map(
        &self,
        args: &Value,
        cancel: &CancelFlag,
        emitter: Option<&OutputEmitter>,
    ) -> Result<HandlerOutcome, String> {
        let limit = arg_u64(args, "limit").unwrap_or(300).clamp(20, 800) as usize;
        let query = arg_str(args, "query").map(|s| s.to_ascii_lowercase());
        let raw_path = arg_str(args, "path");
        let resolved_path = match raw_path {
            Some(p) => {
                if path_has_parent_segment(p) {
                    return Err("blood_map: la ruta no puede salir del workspace".to_string());
                }
                Some(self.resolve_path(p)?)
            }
            None => None,
        };
        let is_blood_project = self.blood_bin.is_some()
            && (self.workspace.join("blood").join("package.blood").exists()
                || self.workspace.join("package.blood").exists());
        if is_blood_project && let Some(bin) = &self.blood_bin {
            let mut cmd_args = vec![
                "--db".to_string(),
                self.state_dir
                    .join("blood-store")
                    .to_string_lossy()
                    .to_string(),
                "map".to_string(),
                "--json".to_string(),
                "--outline".to_string(),
                "--sig".to_string(),
                "--deps".to_string(),
                "--limit".to_string(),
                limit.to_string(),
            ];
            if let Some(path) = &resolved_path {
                cmd_args.push(self.relative_display(path));
            }
            let out = run_process(
                bin,
                &cmd_args,
                &self.workspace,
                Duration::from_secs(60),
                cancel,
                emitter,
            )
            .await;
            if out.cancelled {
                return Ok(HandlerOutcome {
                    text: "Mapa cancelado.".to_string(),
                    is_error: true,
                    diff: None,
                    verify_passed: None,
                    duration_us: out.duration_us,
                    cancelled: true,
                });
            }
            if out.ok() {
                if let Ok(value) = serde_json::from_str::<Value>(&out.stdout) {
                    let text = format_map_json(&value, query.as_deref(), limit);
                    return Ok(HandlerOutcome {
                        text,
                        is_error: false,
                        diff: None,
                        verify_passed: None,
                        duration_us: out.duration_us,
                        cancelled: false,
                    });
                }
                if !out.stdout.trim().is_empty() {
                    return Ok(HandlerOutcome {
                        text: out.stdout,
                        is_error: false,
                        diff: None,
                        verify_passed: None,
                        duration_us: out.duration_us,
                        cancelled: false,
                    });
                }
            }
        }
        // Fallback Rust: mapa de símbolos ligero (o workspace sin paquete Blood).
        let (text, count) = self.rust_map(resolved_path.as_deref(), query.as_deref(), limit)?;
        let text = if count == 0 {
            "Sin símbolos Blood reconocibles en el workspace. Si es un proyecto Rust/Blood, crea o abre el subdirectorio con Cargo.toml/package.blood y vuelve a ejecutar blood_map. Si es JS/TS/Python/HTML estático u otro lenguaje, explora con blood_find (bfd) o blood_grep (bgrep), crea/edita con write_file/edit_file y valida con exec_shell (p. ej. `node --check archivo.js`, `npm install`, `npm test`)."
                .to_string()
        } else {
            text
        };
        Ok(HandlerOutcome {
            text,
            is_error: false,
            diff: None,
            verify_passed: None,
            duration_us: 0,
            cancelled: false,
        })
    }

    fn rust_map(
        &self,
        raw_base: Option<&Path>,
        query: Option<&str>,
        limit: usize,
    ) -> Result<(String, usize), String> {
        let base = match raw_base {
            Some(path) => {
                if !path.exists() {
                    return Err(format!(
                        "blood_map: ruta no encontrada: {}",
                        self.relative_display(path)
                    ));
                }
                path.to_path_buf()
            }
            None => self.root_canon.clone(),
        };
        let mut files = Vec::new();
        if base.is_file() {
            files.push(base);
        } else {
            walk_files(&base, &mut files, 20_000);
        }
        let mut by_file: Vec<(String, Vec<String>)> = Vec::new();
        let mut total = 0usize;
        let mut omitted = 0usize;
        let re = RegexBuilder::new(
            r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(?:unsafe\s+)?(fn|struct|enum|trait|impl|mod|const|static|type|class|def|function)\s+([A-Za-z_][A-Za-z0-9_]*)",
        )
        .build()
        .ok();
        for file in files {
            let rel = self.relative_display(&file);
            let lower_rel = rel.to_ascii_lowercase();
            let ext = file
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if !matches!(
                ext.as_str(),
                "rs" | "blood"
                    | "ts"
                    | "tsx"
                    | "js"
                    | "jsx"
                    | "py"
                    | "go"
                    | "java"
                    | "c"
                    | "h"
                    | "cpp"
                    | "hpp"
                    | "cs"
            ) {
                continue;
            }
            let Ok(bytes) = std::fs::read(&file) else {
                continue;
            };
            if bytes.len() > 400_000 {
                continue;
            }
            let content = String::from_utf8_lossy(&bytes);
            let Some(re) = &re else {
                break;
            };
            let mut entries: Vec<String> = Vec::new();
            for (idx, line) in content.lines().enumerate() {
                if let Some(caps) = re.captures(line) {
                    let kind = caps.get(1).map(|m| m.as_str()).unwrap_or("symbol");
                    let name = caps.get(2).map(|m| m.as_str()).unwrap_or("");
                    let sig_line = line.trim();
                    let sig: String = sig_line.chars().take(110).collect();
                    if let Some(q) = query
                        && !name.to_ascii_lowercase().contains(q)
                        && !lower_rel.contains(q)
                        && !sig.to_ascii_lowercase().contains(q)
                    {
                        continue;
                    }
                    if total >= limit {
                        omitted += 1;
                        continue;
                    }
                    entries.push(format!("  L{}:{} {name} — {sig}", idx + 1, kind));
                    total += 1;
                }
            }
            if !entries.is_empty() {
                by_file.push((rel, entries));
            }
        }
        let mut out = String::from(
            "# Mapa estructural (fallback Rust; blood map no disponible o sin paquete)\n",
        );
        if let Some(q) = query {
            out.push_str(&format!("# filtro: {q}\n"));
        }
        for (rel, entries) in &by_file {
            out.push_str(rel);
            out.push('\n');
            for e in entries {
                out.push_str(e);
                out.push('\n');
            }
        }
        if omitted > 0 {
            out.push_str(&format!(
                "… +{omitted} símbolos omitidos; pasa query o reduce el ámbito.\n"
            ));
        }
        Ok((out, total))
    }

    async fn run_blood_grep(
        &self,
        args: &Value,
        cancel: &CancelFlag,
        emitter: Option<&OutputEmitter>,
    ) -> Result<HandlerOutcome, String> {
        let pattern = arg_str(args, "pattern")
            .ok_or_else(|| "blood_grep: falta 'pattern'".to_string())?
            .to_string();
        if pattern.chars().count() > 2048 {
            return Err("blood_grep: patrón demasiado largo".to_string());
        }
        let limit = arg_u64(args, "limit").unwrap_or(40).clamp(1, 200);
        let literal = arg_bool(args, "literal").unwrap_or(false);
        let case_sensitive = arg_bool(args, "case_sensitive").unwrap_or(true);
        let path = arg_str(args, "path").unwrap_or(".").to_string();
        let glob = arg_str(args, "glob").map(|s| s.to_string());
        let search_root = self.resolve_path(&path)?;
        if !search_root.exists() {
            return Err(format!("blood_grep: ruta no encontrada: {path}"));
        }

        if let Some(bin) = &self.bgrep {
            let mut argv: Vec<String> = vec!["--json".into(), "-m".into(), limit.to_string()];
            if literal {
                argv.push("-F".into());
            }
            if !case_sensitive {
                argv.push("-i".into());
            }
            if let Some(g) = &glob {
                argv.push("-g".into());
                argv.push(g.clone());
            }
            argv.push("--".into());
            argv.push(pattern.clone());
            argv.push(self.relative_display(&search_root));
            let out = run_process(
                bin,
                &argv,
                &self.workspace,
                Duration::from_secs(30),
                cancel,
                emitter,
            )
            .await;
            if out.cancelled {
                return Ok(HandlerOutcome {
                    text: "Búsqueda cancelada.".to_string(),
                    is_error: true,
                    diff: None,
                    verify_passed: None,
                    duration_us: out.duration_us,
                    cancelled: true,
                });
            }
            if out.exit_code == Some(0) || out.exit_code == Some(1) {
                let text = format_rg_json(&out.stdout, limit as usize);
                if !text.trim().is_empty() {
                    return Ok(HandlerOutcome {
                        text,
                        is_error: false,
                        diff: None,
                        verify_passed: None,
                        duration_us: out.duration_us,
                        cancelled: false,
                    });
                }
                if out.stdout.trim().is_empty() || out.exit_code == Some(1) {
                    return Ok(HandlerOutcome {
                        text: "(sin coincidencias)".to_string(),
                        is_error: false,
                        diff: None,
                        verify_passed: None,
                        duration_us: out.duration_us,
                        cancelled: false,
                    });
                }
                // Salida no vacía pero no JSON reconocible: caer al fallback Rust.
            }
            // Si bgrep falla de verdad, probar fallback Rust.
        }
        let text = self.rust_grep(
            &search_root,
            &pattern,
            literal,
            case_sensitive,
            glob.as_deref(),
            limit as usize,
        )?;
        let text = if text.trim().is_empty() {
            "(sin coincidencias)".to_string()
        } else {
            text
        };
        Ok(HandlerOutcome {
            text,
            is_error: false,
            diff: None,
            verify_passed: None,
            duration_us: 0,
            cancelled: false,
        })
    }

    fn rust_grep(
        &self,
        root: &Path,
        pattern: &str,
        literal: bool,
        case_sensitive: bool,
        glob: Option<&str>,
        limit: usize,
    ) -> Result<String, String> {
        let expr = if literal {
            regex::escape(pattern)
        } else {
            pattern.to_string()
        };
        let re = RegexBuilder::new(&expr)
            .case_insensitive(!case_sensitive)
            .build()
            .map_err(|e| format!("regex inválida: {e}"))?;
        let glob_re = glob.and_then(compile_glob);
        let mut files = Vec::new();
        if root.is_file() {
            files.push(root.to_path_buf());
        } else {
            walk_files(root, &mut files, 20_000);
        }
        let mut out = String::new();
        let mut count = 0usize;
        for file in files {
            let rel = self.relative_display(&file);
            if let Some(glob_re) = &glob_re
                && !glob_re.is_match(&rel)
            {
                continue;
            }
            let ext = file
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if is_binary_ext(&ext) {
                continue;
            }
            let Ok(meta) = std::fs::metadata(&file) else {
                continue;
            };
            if meta.len() > 2_000_000 {
                continue;
            }
            let Ok(bytes) = std::fs::read(&file) else {
                continue;
            };
            if bytes.iter().take(4096).any(|b| *b == 0) {
                continue;
            }
            let content = String::from_utf8_lossy(&bytes);
            for (idx, line) in content.lines().enumerate() {
                if re.is_match(line) {
                    if count >= limit {
                        break;
                    }
                    let trimmed: String = line.trim().chars().take(200).collect();
                    out.push_str(&format!("{rel}:{}:{trimmed}\n", idx + 1));
                    count += 1;
                }
            }
            if count >= limit {
                break;
            }
        }
        Ok(out)
    }

    async fn run_blood_find(
        &self,
        args: &Value,
        cancel: &CancelFlag,
        emitter: Option<&OutputEmitter>,
    ) -> Result<HandlerOutcome, String> {
        let glob = arg_str(args, "glob").unwrap_or("*").to_string();
        let limit = arg_u64(args, "limit").unwrap_or(80).clamp(1, 500);
        let path = arg_str(args, "path").unwrap_or(".").to_string();
        let root = self.resolve_path(&path)?;
        if !root.exists() {
            return Err(format!("blood_find: ruta no encontrada: {path}"));
        }
        if let Some(bin) = &self.bfd {
            let mut argv: Vec<String> = vec![
                "--format".into(),
                "{}".into(),
                "-t".into(),
                "f".into(),
                "--max-results".into(),
                limit.to_string(),
            ];
            if glob != "*" {
                argv.push("-g".into());
                argv.push(glob.clone());
            }
            argv.push(self.relative_display(&root));
            let out = run_process(
                bin,
                &argv,
                &self.workspace,
                Duration::from_secs(20),
                cancel,
                emitter,
            )
            .await;
            if out.cancelled {
                return Ok(HandlerOutcome {
                    text: "Búsqueda cancelada.".to_string(),
                    is_error: true,
                    diff: None,
                    verify_passed: None,
                    duration_us: out.duration_us,
                    cancelled: true,
                });
            }
            if out.ok() {
                let text = if out.stdout.trim().is_empty() {
                    "(sin archivos)".to_string()
                } else {
                    out.stdout.trim().to_string()
                };
                return Ok(HandlerOutcome {
                    text,
                    is_error: false,
                    diff: None,
                    verify_passed: None,
                    duration_us: out.duration_us,
                    cancelled: false,
                });
            }
        }
        let mut files = Vec::new();
        if root.is_file() {
            files.push(root);
        } else {
            walk_files(&root, &mut files, 20_000);
        }
        let mut out = String::new();
        let mut count = 0usize;
        let glob_re = if glob == "*" {
            None
        } else {
            compile_glob(&glob)
        };
        let match_all = glob == "*";
        for file in files {
            let rel = self.relative_display(&file);
            if match_all
                || glob_re
                    .as_ref()
                    .map(|re| re.is_match(&rel))
                    .unwrap_or(false)
            {
                out.push_str(&rel);
                out.push('\n');
                count += 1;
                if count >= limit as usize {
                    break;
                }
            }
        }
        if out.is_empty() {
            out.push_str("(sin archivos)");
        }
        Ok(HandlerOutcome {
            text: out,
            is_error: false,
            diff: None,
            verify_passed: None,
            duration_us: 0,
            cancelled: false,
        })
    }

    async fn run_blood_json(
        &self,
        args: &Value,
        cancel: &CancelFlag,
        emitter: Option<&OutputEmitter>,
    ) -> Result<HandlerOutcome, String> {
        let query = arg_str(args, "query")
            .ok_or_else(|| "blood_json: falta 'query'".to_string())?
            .to_string();
        let file = arg_str(args, "file")
            .ok_or_else(|| "blood_json: falta 'file'".to_string())?
            .to_string();
        let resolved = self.resolve_path(&file)?;
        let rel = self.relative_display(&resolved);
        if let Some(bin) = &self.bjq {
            let argv = vec![
                "-c".to_string(),
                "--".to_string(),
                query.clone(),
                rel.clone(),
            ];
            let out = run_process(
                bin,
                &argv,
                &self.workspace,
                Duration::from_secs(20),
                cancel,
                emitter,
            )
            .await;
            if out.cancelled {
                return Ok(HandlerOutcome {
                    text: "Consulta JSON cancelada.".to_string(),
                    is_error: true,
                    diff: None,
                    verify_passed: None,
                    duration_us: out.duration_us,
                    cancelled: true,
                });
            }
            if out.ok() {
                let text = if out.stdout.trim().is_empty() {
                    "(sin salida)".to_string()
                } else {
                    out.stdout.trim().to_string()
                };
                return Ok(HandlerOutcome {
                    text,
                    is_error: false,
                    diff: None,
                    verify_passed: None,
                    duration_us: out.duration_us,
                    cancelled: false,
                });
            }
            if out.spawn_error.is_none() {
                let reason = out.combined();
                return Err(format!("bjq falló: {}", reason.trim()));
            }
        }
        // Fallback: pointer JSON simple (.foo.bar) o compactado.
        let content = std::fs::read_to_string(&resolved)
            .map_err(|e| format!("no se pudo leer {rel}: {e}"))?;
        let value: Value =
            serde_json::from_str(&content).map_err(|e| format!("JSON inválido en {rel}: {e}"))?;
        let result = if let Some(rest) = query.trim().strip_prefix('.') {
            let pointer = if rest.is_empty() {
                String::new()
            } else {
                format!("/{}", rest.replace('.', "/"))
            };
            value.pointer(&pointer).cloned().unwrap_or(Value::Null)
        } else {
            return Err(
                "blood_json: bjq no está disponible; usa un query tipo .campo.subcampo".to_string(),
            );
        };
        let text = serde_json::to_string(&result).unwrap_or_else(|_| "null".to_string());
        Ok(HandlerOutcome {
            text,
            is_error: false,
            diff: None,
            verify_passed: None,
            duration_us: 0,
            cancelled: false,
        })
    }

    fn run_read_file(&self, args: &Value) -> Result<HandlerOutcome, String> {
        let raw = arg_str(args, "path").ok_or_else(|| "read_file: falta 'path'".to_string())?;
        let path = self.resolve_path(raw)?;
        let meta = std::fs::metadata(&path).map_err(|e| format!("no se pudo leer '{raw}': {e}"))?;
        if meta.is_dir() {
            return Err(format!("'{raw}' es un directorio; usa blood_find"));
        }
        if meta.len() > 2_000_000 {
            return Err(format!(
                "'{raw}' es demasiado grande ({} bytes); usa blood_grep o blood_map",
                meta.len()
            ));
        }
        let bytes = std::fs::read(&path).map_err(|e| format!("no se pudo leer '{raw}': {e}"))?;
        if bytes.iter().take(4096).any(|b| *b == 0) {
            return Err(format!("'{raw}' parece binario"));
        }
        let content = String::from_utf8_lossy(&bytes);
        let lines: Vec<&str> = content.lines().collect();
        let total = lines.len();
        let rel = self.relative_display(&path);
        if total == 0 {
            let out = format!("{rel} (archivo vacío, 0 líneas)\n");
            return Ok(HandlerOutcome {
                text: out,
                is_error: false,
                diff: None,
                verify_passed: None,
                duration_us: 0,
                cancelled: false,
            });
        }
        let start = arg_usize(args, "start_line").unwrap_or(1).max(1);
        let default_end = start.saturating_add(249);
        let requested_end = arg_usize(args, "end_line").unwrap_or(default_end);
        if requested_end < start {
            return Err(format!(
                "rango inválido: end_line ({requested_end}) < start_line ({start})"
            ));
        }
        if start > total {
            return Err(format!(
                "rango fuera del archivo: '{raw}' tiene {total} líneas"
            ));
        }
        let end = requested_end.min(start.saturating_add(299)).min(total);
        let mut out = format!("{rel} (líneas {start}-{end} de {total})\n");
        for (idx, line) in lines.iter().enumerate() {
            let n = idx + 1;
            if n < start {
                continue;
            }
            if n > end {
                break;
            }
            out.push_str(&format!("{n:>5}: {line}\n"));
        }
        if end < total {
            out.push_str(&format!(
                "… quedan {} líneas; pide otro rango (start_line={}).\n",
                total - end,
                end + 1
            ));
        }
        Ok(HandlerOutcome {
            text: out,
            is_error: false,
            diff: None,
            verify_passed: None,
            duration_us: 0,
            cancelled: false,
        })
    }

    fn run_edit_file(&self, args: &Value) -> Result<HandlerOutcome, String> {
        let raw = arg_str(args, "path").ok_or_else(|| "edit_file: falta 'path'".to_string())?;
        let old = arg_str(args, "old_string")
            .ok_or_else(|| "edit_file: falta 'old_string'".to_string())?;
        let new = arg_str(args, "new_string")
            .ok_or_else(|| "edit_file: falta 'new_string'".to_string())?;
        let replace_all = arg_bool(args, "replace_all").unwrap_or(false);
        if old.is_empty() {
            return Err("edit_file: old_string no puede estar vacío".to_string());
        }
        if old == new {
            return Err("edit_file: old_string y new_string son idénticos".to_string());
        }
        let path = self.resolve_path(raw)?;
        if let Some(reason) = self.is_protected_write(&path) {
            return Err(format!("edit_file denegado: {reason}"));
        }
        let meta =
            std::fs::metadata(&path).map_err(|e| format!("edit_file: no existe '{raw}': {e}"))?;
        if !meta.is_file() {
            return Err(format!("edit_file: '{raw}' no es un archivo"));
        }
        if meta.len() > 3_000_000 {
            return Err(format!(
                "edit_file: '{raw}' demasiado grande para edición quirúrgica"
            ));
        }
        let bytes = std::fs::read(&path).map_err(|e| format!("no se pudo leer '{raw}': {e}"))?;
        let content = String::from_utf8(bytes).map_err(|_| {
            format!("edit_file: '{raw}' no es UTF-8 válido; usa write_file para reemplazarlo")
        })?;
        let count = content.matches(old).count();
        if count == 0 {
            let first_trim = old.lines().next().unwrap_or("").trim();
            let hint = content
                .lines()
                .position(|line| !first_trim.is_empty() && line.trim() == first_trim)
                .map(|idx| {
                    format!(
                        "; hay una línea parecida en L{} (revisa indentación/contexto)",
                        idx + 1
                    )
                })
                .unwrap_or_default();
            return Err(format!(
                "edit_file: old_string no encontrado en {raw}{hint}. Lee el rango actual con read_file y copia el texto exacto."
            ));
        }
        if count > 1 && !replace_all {
            let mut lines = Vec::new();
            for (idx, _) in content.match_indices(old).take(8) {
                let line = content[..idx].bytes().filter(|b| *b == b'\n').count() + 1;
                lines.push(line.to_string());
            }
            return Err(format!(
                "edit_file: old_string aparece {count} veces en {raw} (líneas {}). Añade contexto para que sea único o usa replace_all=true.",
                lines.join(", ")
            ));
        }
        let updated = if replace_all {
            content.replace(old, new)
        } else {
            content.replacen(old, new, 1)
        };
        std::fs::write(&path, updated.as_bytes())
            .map_err(|e| format!("edit_file: no se pudo escribir '{raw}': {e}"))?;
        let rel = self.relative_display(&path);
        let before_clip: String = old.chars().take(6000).collect();
        let after_clip: String = new.chars().take(6000).collect();
        let (added, removed) = diff_stats(&before_clip, &after_clip);
        let replaced = if replace_all { count } else { 1 };
        Ok(HandlerOutcome {
            text: format!(
                "edit_file OK: {rel} actualizado ({replaced} reemplazo{}, +{added}/-{removed} líneas).",
                if replaced == 1 { "" } else { "s" }
            ),
            is_error: false,
            diff: Some(DiffInfo {
                path: rel,
                before: before_clip,
                after: after_clip,
                added,
                removed,
            }),
            verify_passed: None,
            duration_us: 0,
            cancelled: false,
        })
    }

    fn run_write_file(&self, args: &Value) -> Result<HandlerOutcome, String> {
        let raw = arg_str(args, "path").ok_or_else(|| "write_file: falta 'path'".to_string())?;
        let content = args
            .get("content")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "write_file: falta 'content'".to_string())?;
        let path = self.resolve_path(raw)?;
        if let Some(reason) = self.is_protected_write(&path) {
            return Err(format!("write_file denegado: {reason}"));
        }
        if path.is_dir() {
            return Err(format!("write_file: '{raw}' es un directorio"));
        }
        let previous = std::fs::read_to_string(&path).unwrap_or_default();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("write_file: no se pudo crear directorio: {e}"))?;
        }
        std::fs::write(&path, content.as_bytes())
            .map_err(|e| format!("write_file: no se pudo escribir '{raw}': {e}"))?;
        let rel = self.relative_display(&path);
        let before_clip: String = previous.chars().take(6000).collect();
        let after_clip: String = content.chars().take(6000).collect();
        let (added, removed) = diff_stats(&before_clip, &after_clip);
        let lines = content.lines().count();
        Ok(HandlerOutcome {
            text: format!(
                "write_file OK: {rel} escrito ({} bytes, {lines} líneas, +{added}/-{removed}).",
                content.len()
            ),
            is_error: false,
            diff: Some(DiffInfo {
                path: rel,
                before: before_clip,
                after: after_clip,
                added,
                removed,
            }),
            verify_passed: None,
            duration_us: 0,
            cancelled: false,
        })
    }

    fn run_create_project(&self, args: &Value) -> Result<HandlerOutcome, String> {
        let raw_name =
            arg_str(args, "name").ok_or_else(|| "create_project: falta 'name'".to_string())?;
        let lower_name = raw_name.to_ascii_lowercase();
        if matches!(lower_name.as_str(), ".git" | ".kitsune" | "." | "..") {
            return Err(format!(
                "create_project: nombre reservado o inválido '{raw_name}'"
            ));
        }
        let slug = slugify_project_name(raw_name);
        if slug.is_empty() {
            return Err("create_project: nombre inválido".to_string());
        }
        let parent = match arg_str(args, "parent") {
            Some(raw) => normalize_project_parent(raw)?,
            None => None,
        };
        let parent_path = match &parent {
            Some(rel) => self.resolve_path(rel)?,
            None => self.root_canon.clone(),
        };
        if let Some(reason) = self.is_protected_write(&parent_path) {
            return Err(format!("create_project denegado: {reason}"));
        }
        if let Ok(meta) = std::fs::metadata(&parent_path)
            && !meta.is_dir()
        {
            return Err(format!(
                "create_project: parent '{}' no es un directorio",
                parent.as_deref().unwrap_or(".")
            ));
        }
        let rel_input = match &parent {
            Some(p) => format!("{p}/{slug}"),
            None => slug.clone(),
        };
        let target = self.resolve_path(&rel_input)?;
        if !target.starts_with(&self.root_canon) {
            return Err(format!(
                "create_project: ruta fuera del workspace: {rel_input}"
            ));
        }
        if let Some(reason) = self.is_protected_write(&target) {
            return Err(format!("create_project denegado: {reason}"));
        }
        let rel = self.relative_display(&target);
        match std::fs::metadata(&target) {
            Ok(meta) if meta.is_dir() => {
                return Ok(HandlerOutcome {
                    text: format!(
                        "create_project OK: {rel} ya existe (ruta: {}).",
                        target.display()
                    ),
                    is_error: false,
                    diff: None,
                    verify_passed: None,
                    duration_us: 0,
                    cancelled: false,
                });
            }
            Ok(_) => {
                return Err(format!(
                    "create_project: '{rel}' ya existe y no es un directorio"
                ));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(format!(
                    "create_project: no se pudo comprobar '{rel}': {err}"
                ));
            }
        }
        std::fs::create_dir_all(&parent_path)
            .map_err(|e| format!("create_project: no se pudo crear carpeta padre: {e}"))?;
        std::fs::create_dir_all(&target)
            .map_err(|e| format!("create_project: no se pudo crear '{rel}': {e}"))?;
        let mut readme_created = false;
        if let Some(description) = arg_str(args, "description") {
            let readme = target.join("README.md");
            if !readme.exists() {
                let body = format!("# {raw_name}\n\n{description}\n");
                std::fs::write(&readme, body.as_bytes())
                    .map_err(|e| format!("create_project: no se pudo escribir README.md: {e}"))?;
                readme_created = true;
            }
        }
        let readme_note = if readme_created {
            " README.md creado con la descripción."
        } else {
            ""
        };
        Ok(HandlerOutcome {
            text: format!(
                "create_project OK: {rel}/ creado en {}.{readme_note} Usa rutas relativas como {rel}/index.html en write_file/edit_file.",
                target.display()
            ),
            is_error: false,
            diff: None,
            verify_passed: None,
            duration_us: 0,
            cancelled: false,
        })
    }

    async fn run_shell(
        &self,
        args: &Value,
        cancel: &CancelFlag,
        emitter: Option<&OutputEmitter>,
    ) -> Result<HandlerOutcome, String> {
        let command = arg_str(args, "command")
            .ok_or_else(|| "exec_shell: falta 'command'".to_string())?
            .to_string();
        // En Windows rechaza cuanto antes sintaxis bash que PowerShell 5.1 no
        // puede ejecutar (mejor un error claro que un fallo silencioso).
        if cfg!(target_os = "windows") {
            if contains_bash_heredoc(&command) {
                return Err(
                    "exec_shell: los heredocs bash (<<) no están soportados en PowerShell; usa write_file/edit_file para crear el archivo o una here-string de PowerShell (@'...'@)."
                        .to_string(),
                );
            }
            if contains_unquoted(&command, "||") {
                return Err(
                    "exec_shell: el operador || no existe en PowerShell; usa `;` o un bloque if (por ejemplo: `if (-not $?) { ... }`)."
                        .to_string(),
                );
            }
        }
        // En Windows adapta las formas bash habituales a PowerShell 5.1.
        let command = normalize_shell_command(&command);
        let background = args
            .get("background")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let timeout_ms = arg_u64(args, "timeout_ms")
            .unwrap_or(120_000)
            .clamp(1_000, 600_000);
        let (program, argv): (&str, Vec<String>) = if cfg!(target_os = "windows") {
            let script = powershell_script(&command);
            let encoded = encode_utf16le_base64(&script);
            if encoded.len() > MAX_ENCODED_COMMAND_LEN {
                return Err(format!(
                    "exec_shell: comando demasiado largo para PowerShell ({} caracteres codificados; máximo {MAX_ENCODED_COMMAND_LEN})",
                    encoded.len()
                ));
            }
            (
                "powershell.exe",
                vec![
                    "-NoLogo".into(),
                    "-NoProfile".into(),
                    "-NonInteractive".into(),
                    "-ExecutionPolicy".into(),
                    "Bypass".into(),
                    "-EncodedCommand".into(),
                    encoded,
                ],
            )
        } else {
            ("sh", vec!["-c".into(), command.clone()])
        };
        if background {
            let preview = truncate_for_tool(&command, 200);
            return self
                .run_shell_background(program, &argv, &command, &preview)
                .await;
        }
        let out = run_process(
            Path::new(program),
            &argv,
            &self.workspace,
            Duration::from_millis(timeout_ms),
            cancel,
            emitter,
        )
        .await;
        let mut text = if cfg!(target_os = "windows") {
            clean_powershell_output(&out.combined())
        } else {
            out.combined()
        };
        if !out.ok() && out.spawn_error.is_none() {
            match out.exit_code {
                Some(code) => text.push_str(&format!("\n[exit code {code}]")),
                None => text.push_str("\n[sin exit code]"),
            }
        }
        Ok(HandlerOutcome {
            text,
            is_error: !out.ok(),
            diff: None,
            verify_passed: None,
            duration_us: out.duration_us,
            cancelled: out.cancelled,
        })
    }

    /// Lista los procesos en segundo plano registrados con estado
    /// (vivo/muerto), PID, comando y rutas de log. Limpia los ya muertos.
    fn run_process_list(&self, _args: &Value) -> Result<HandlerOutcome, String> {
        let mut registry = background_registry()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut entries: Vec<(u32, BackgroundProcess)> = registry
            .iter()
            .map(|(pid, proc)| (*pid, proc.clone()))
            .collect();
        entries.sort_by_key(|(pid, _)| *pid);
        let mut out = String::new();
        let mut vivos = 0usize;
        let mut muertos = 0usize;
        if entries.is_empty() {
            out.push_str("No hay procesos en segundo plano registrados.");
        } else {
            let ahora_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            out.push_str("Procesos en segundo plano:\n");
            let mut muertos_pids: Vec<u32> = Vec::new();
            for (pid, proc) in &entries {
                let vivo = is_process_alive(*pid);
                let estado = if vivo {
                    "vivo"
                } else {
                    muertos_pids.push(*pid);
                    "muerto"
                };
                if vivo {
                    vivos += 1;
                } else {
                    muertos += 1;
                }
                let elapsed_s = ahora_ms.saturating_sub(proc.started_at_ms) / 1000;
                out.push_str(&format!(
                    "  PID {pid} | {estado} | iniciado hace ~{elapsed_s}s | comando: {}\n    Log stdout: {}\n    Log stderr: {}\n",
                    proc.command,
                    proc.log_stdout.display(),
                    proc.log_stderr.display()
                ));
            }
            // Eliminar del registro los que ya murieron (una sola sonda por PID).
            for pid in muertos_pids {
                registry.remove(&pid);
            }
        }
        Ok(HandlerOutcome {
            text: format!("{out}\nResumen: {vivos} vivo(s), {muertos} muerto(s)."),
            is_error: false,
            diff: None,
            verify_passed: None,
            duration_us: 0,
            cancelled: false,
        })
    }

    /// Mata el árbol de un proceso en segundo plano registrado con
    /// `kill_pid` (taskkill /T /F en Windows) y lo elimina del registro.
    fn run_process_kill(&self, args: &Value) -> Result<HandlerOutcome, String> {
        let pid: u32 = arg_u64(args, "pid")
            .and_then(|p| u32::try_from(p).ok())
            .ok_or_else(|| "process_kill: falta o inválido 'pid'".to_string())?;
        {
            let registry = background_registry()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !registry.contains_key(&pid) {
                return Err(format!(
                    "No se encontró un proceso en segundo plano con PID {pid} (usa process_list)."
                ));
            }
        }
        kill_pid(Some(pid));
        std::thread::sleep(std::time::Duration::from_millis(200));
        let aun_vivo = is_process_alive(pid);
        background_registry()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&pid);
        if aun_vivo {
            Ok(HandlerOutcome {
                text: format!(
                    "Se ordenó terminar el árbol del PID {pid}; comprueba con process_list."
                ),
                is_error: false,
                diff: None,
                verify_passed: None,
                duration_us: 0,
                cancelled: false,
            })
        } else {
            Ok(HandlerOutcome {
                text: format!("Proceso PID {pid} y su árbol terminados correctamente."),
                is_error: false,
                diff: None,
                verify_passed: None,
                duration_us: 0,
                cancelled: false,
            })
        }
    }

    /// Lanza el comando en segundo plano con stdout/stderr redirigidos a
    /// archivos de log bajo `<state_dir>/logs/`. Espera un instante corto: si
    /// el proceso muere al arrancar devuelve el error y los logs (para que el
    /// agente pueda corregir el código); si sigue vivo devuelve el PID y las
    /// rutas de log para que pueda verificar el servicio (p. ej. HTTP).
    async fn run_shell_background(
        &self,
        program: &str,
        argv: &[String],
        command: &str,
        preview: &str,
    ) -> Result<HandlerOutcome, String> {
        let start = Instant::now();
        let logs_dir = self.state_dir.join("logs");
        std::fs::create_dir_all(&logs_dir)
            .map_err(|e| format!("exec_shell: no se pudo crear carpeta de logs: {e}"))?;
        static BG_SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = BG_SEQ.fetch_add(1, Ordering::Relaxed);
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let base = format!("exec-{stamp}-{}-{seq}", std::process::id());
        let log_path = logs_dir.join(format!("{base}.log"));
        let err_path = logs_dir.join(format!("{base}.err"));
        let stdout_file = std::fs::File::create(&log_path)
            .map_err(|e| format!("exec_shell: no se pudo crear log: {e}"))?;
        let stderr_file = std::fs::File::create(&err_path)
            .map_err(|e| format!("exec_shell: no se pudo crear log de errores: {e}"))?;

        let (spawn_program, spawn_argv): (&str, Vec<String>) = if cfg!(target_os = "windows") {
            (program, argv.to_vec())
        } else {
            (
                "sh",
                vec![
                    "-c".into(),
                    format!("nohup sh -c {} &", shell_single_quote(command)),
                ],
            )
        };
        let mut child_cmd = std::process::Command::new(spawn_program);
        child_cmd
            .args(&spawn_argv)
            .current_dir(&self.workspace)
            .stdin(Stdio::null())
            .stdout(Stdio::from(stdout_file))
            .stderr(Stdio::from(stderr_file));
        sanitize_std_command_env(&mut child_cmd);
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt as _;
            // CREATE_NO_WINDOW + CREATE_NEW_PROCESS_GROUP: sin consola visible
            // y grupo propio para que el proceso sobreviva al comando padre.
            child_cmd.creation_flags(0x0800_0000 | 0x0000_0200);
        }
        let mut child = child_cmd.spawn().map_err(|e| {
            format!("exec_shell: no se pudo iniciar el proceso en segundo plano: {e}")
        })?;
        let pid = child.id();
        // Sondeo hasta 800 ms: detecta pronto un fallo de arranque (sin esperar
        // siempre el máximo) y tolera arranques lentos de PowerShell bajo carga.
        let deadline = tokio::time::Instant::now() + Duration::from_millis(800);
        let mut exit_status = None;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    exit_status = Some(status);
                    break;
                }
                Ok(None) if tokio::time::Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                _ => break,
            }
        }
        let duration_us = start.elapsed().as_micros() as u64;
        match exit_status {
            Some(status) => {
                let code = status
                    .code()
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "desconocido".into());
                let mut logs = read_log_tail(&log_path);
                let err_log = read_log_tail(&err_path);
                if !err_log.trim().is_empty() {
                    if !logs.trim().is_empty() {
                        logs.push('\n');
                    }
                    logs.push_str(&err_log);
                }
                if cfg!(target_os = "windows") {
                    logs = clean_powershell_output(&logs);
                }
                let logs = truncate_for_tool(&logs, 8_000);
                Ok(HandlerOutcome {
                    text: format!(
                        "El proceso en segundo plano terminó inmediatamente (código {code}).\nComando: {preview}\nLog stdout: {}\nLog stderr: {}\n--- salida ---\n{}",
                        log_path.display(),
                        err_path.display(),
                        if logs.trim().is_empty() {
                            "(sin salida)"
                        } else {
                            logs.as_str()
                        }
                    ),
                    is_error: true,
                    diff: None,
                    verify_passed: None,
                    duration_us,
                    cancelled: false,
                })
            }
            _ => {
                // Registrar para poder listarlo/matarlo con process_list/process_kill.
                background_registry()
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .insert(
                        pid,
                        BackgroundProcess {
                            command: preview.to_string(),
                            log_stdout: log_path.clone(),
                            log_stderr: err_path.clone(),
                            started_at_ms: stamp as u64,
                        },
                    );
                Ok(HandlerOutcome {
                    text: format!(
                        "Proceso iniciado en segundo plano (PID {pid}).\nComando: {preview}\nLog stdout: {}\nLog stderr: {}\nEspera un momento y comprueba que responde de verdad (p. ej. `Invoke-WebRequest http://localhost:<puerto> -UseBasicParsing`); si falla, lee los logs con read_file, corrige el código y vuelve a intentarlo. No afirmes que funciona sin verificarlo.",
                        log_path.display(),
                        err_path.display()
                    ),
                    is_error: false,
                    diff: None,
                    verify_passed: None,
                    duration_us,
                    cancelled: false,
                })
            }
        }
    }

    /// Búsqueda web (DuckDuckGo Lite con fallback Bing): título, URL y resumen.
    async fn run_web_search(
        &self,
        args: &Value,
        cancel: &CancelFlag,
    ) -> Result<HandlerOutcome, String> {
        let query = arg_str(args, "query")
            .or_else(|| arg_str(args, "q"))
            .map(str::trim)
            .filter(|query| !query.is_empty())
            .ok_or_else(|| "web_search: falta 'query' (consulta de búsqueda)".to_string())?;
        let max_results = arg_u64(args, "max_results")
            .or_else(|| arg_u64(args, "limit"))
            .unwrap_or(5)
            .clamp(1, 10) as usize;
        let started = Instant::now();
        match crate::blood::web::search(query, max_results, cancel).await {
            Ok(text) => Ok(HandlerOutcome {
                text,
                is_error: false,
                diff: None,
                verify_passed: None,
                duration_us: started.elapsed().as_micros().max(1) as u64,
                cancelled: false,
            }),
            Err(err) if err == crate::blood::web::CANCELLED => Ok(HandlerOutcome {
                text: "Búsqueda web cancelada.".to_string(),
                is_error: true,
                diff: None,
                verify_passed: None,
                duration_us: started.elapsed().as_micros().max(1) as u64,
                cancelled: true,
            }),
            Err(err) => Ok(HandlerOutcome {
                text: err,
                is_error: true,
                diff: None,
                verify_passed: None,
                duration_us: started.elapsed().as_micros().max(1) as u64,
                cancelled: false,
            }),
        }
    }

    /// Descarga una URL pública y devuelve su contenido convertido a texto.
    async fn run_web_fetch(
        &self,
        args: &Value,
        cancel: &CancelFlag,
    ) -> Result<HandlerOutcome, String> {
        let raw_url = arg_str(args, "url")
            .or_else(|| arg_str(args, "href"))
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .ok_or_else(|| "web_fetch: falta 'url' (URL http/https pública)".to_string())?;
        let max_chars = arg_u64(args, "max_chars")
            .unwrap_or(20_000)
            .clamp(500, 60_000) as usize;
        let started = Instant::now();
        match crate::blood::web::fetch_url(raw_url, max_chars, cancel).await {
            Ok(out) => Ok(HandlerOutcome {
                text: out.text,
                is_error: out.status >= 400,
                diff: None,
                verify_passed: None,
                duration_us: started.elapsed().as_micros().max(1) as u64,
                cancelled: false,
            }),
            Err(err) if err == crate::blood::web::CANCELLED => Ok(HandlerOutcome {
                text: "Lectura web cancelada.".to_string(),
                is_error: true,
                diff: None,
                verify_passed: None,
                duration_us: started.elapsed().as_micros().max(1) as u64,
                cancelled: true,
            }),
            Err(err) => Ok(HandlerOutcome {
                text: err,
                is_error: true,
                diff: None,
                verify_passed: None,
                duration_us: started.elapsed().as_micros().max(1) as u64,
                cancelled: false,
            }),
        }
    }

    fn find_blood_package_dir(&self, file_arg: Option<&str>) -> Result<PathBuf, String> {
        if let Some(file) = file_arg {
            let resolved = self.resolve_path(file)?;
            let mut dir = if resolved.is_dir() {
                resolved
            } else {
                resolved
                    .parent()
                    .map(|p| p.to_path_buf())
                    .unwrap_or_else(|| self.root_canon.clone())
            };
            loop {
                if dir.join("package.blood").exists() {
                    return Ok(dir);
                }
                if dir == self.root_canon || !dir.starts_with(&self.root_canon) {
                    break;
                }
                match dir.parent() {
                    Some(parent) => dir = parent.to_path_buf(),
                    None => break,
                }
            }
        }
        let direct = self.workspace.join("blood");
        if direct.join("package.blood").exists() {
            return Ok(direct);
        }
        if self.workspace.join("package.blood").exists() {
            return Ok(self.root_canon.clone());
        }
        // Buscar un package.blood de forma superficial (máx. 2 niveles).
        if let Ok(entries) = std::fs::read_dir(&self.root_canon) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_dir() && p.join("package.blood").exists() {
                    return Ok(p);
                }
            }
        }
        Err(
            "no se encontró package.blood en el workspace (crea un paquete Blood con `blood new`)"
                .to_string(),
        )
    }

    async fn run_blood_verify(
        &self,
        args: &Value,
        cancel: &CancelFlag,
        emitter: Option<&OutputEmitter>,
    ) -> Result<HandlerOutcome, String> {
        let mode = arg_str(args, "mode").unwrap_or("check").to_string();
        let mode = if mode == "test" { "test" } else { "check" };
        let lang_arg = arg_str(args, "lang").unwrap_or("auto");
        let file_arg = arg_str(args, "file").map(|s| s.to_string());
        let lang = if lang_arg == "rust" || lang_arg == "blood" {
            lang_arg.to_string()
        } else {
            match file_arg.as_deref() {
                Some(f) if f.to_ascii_lowercase().ends_with(".blood") => "blood".to_string(),
                _ if self.workspace.join("Cargo.toml").exists() => "rust".to_string(),
                _ if self.workspace.join("blood").join("package.blood").exists()
                    || self.workspace.join("package.blood").exists() =>
                {
                    "blood".to_string()
                }
                _ if self.workspace.join("Cargo.toml").exists() => "rust".to_string(),
                _ if self.workspace.join("blood").join("package.blood").exists() => {
                    "blood".to_string()
                }
                _ => "rust".to_string(),
            }
        };
        if lang == "rust" {
            if !self.workspace.join("Cargo.toml").exists() {
                return Err("blood_verify: no hay Cargo.toml en el workspace (no es un proyecto Rust). Si es un proyecto estático/HTML/JS o de otro lenguaje, verifica con exec_shell (p. ej. node --check, comprobar archivos/HTML) o usa lang=blood/file=*.blood solo si existe un paquete Blood.".to_string());
            }
            let argv: Vec<String> = if mode == "test" {
                vec!["test".into(), "--workspace".into(), "--quiet".into()]
            } else {
                vec![
                    "check".into(),
                    "--workspace".into(),
                    "--message-format".into(),
                    "short".into(),
                ]
            };
            let out = run_process(
                Path::new("cargo"),
                &argv,
                &self.workspace,
                Duration::from_secs(240),
                cancel,
                emitter,
            )
            .await;
            let mut text = out.combined();
            if out.ok() {
                if text.trim().is_empty() {
                    text = format!("cargo {mode} OK: sin errores.");
                } else {
                    text.push_str(&format!("\n[cargo {mode}: OK]"));
                }
            } else if let Some(code) = out.exit_code {
                text.push_str(&format!("\n[cargo {mode}: exit code {code}]"));
            }
            if out.spawn_error.is_some() {
                return Err(format!("blood_verify: no se pudo ejecutar cargo: {text}"));
            }
            Ok(HandlerOutcome {
                text,
                is_error: !out.ok(),
                diff: None,
                verify_passed: if out.cancelled { None } else { Some(out.ok()) },
                duration_us: out.duration_us,
                cancelled: out.cancelled,
            })
        } else {
            let bin = self
                .blood_bin
                .as_ref()
                .ok_or_else(|| "blood_verify: compilador Blood no encontrado (instala blood o define KITSUNE_BLOOD_BIN)".to_string())?;
            let pkg = self.find_blood_package_dir(file_arg.as_deref())?;
            let db = self.state_dir.join("blood-store");
            let mut argv: Vec<String> = vec!["--db".into(), db.to_string_lossy().to_string()];
            if mode == "test" {
                let engine = arg_str(args, "engine").unwrap_or("vm");
                let engine = if engine == "native" { "native" } else { "vm" };
                argv.push("test".into());
                argv.push("--engine".into());
                argv.push(engine.into());
            } else {
                argv.push("check".into());
            }
            if let Some(file) = &file_arg {
                let resolved = self.resolve_path(file)?;
                let rel = resolved
                    .strip_prefix(&pkg)
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_else(|_| resolved.to_string_lossy().to_string());
                argv.push(rel);
            }
            let out =
                run_process(bin, &argv, &pkg, Duration::from_secs(180), cancel, emitter).await;
            let mut text = out.combined();
            if out.ok() {
                if text.trim().is_empty() {
                    text = format!("blood {mode} OK.");
                } else {
                    text.push_str(&format!("\n[blood {mode}: OK]"));
                }
            } else if let Some(code) = out.exit_code {
                text.push_str(&format!("\n[blood {mode}: exit code {code}]"));
            }
            Ok(HandlerOutcome {
                text,
                is_error: !out.ok(),
                diff: None,
                verify_passed: if out.cancelled { None } else { Some(out.ok()) },
                duration_us: out.duration_us,
                cancelled: out.cancelled,
            })
        }
    }

    async fn run_blood_run(
        &self,
        args: &Value,
        cancel: &CancelFlag,
        emitter: Option<&OutputEmitter>,
    ) -> Result<HandlerOutcome, String> {
        let file = arg_str(args, "file")
            .ok_or_else(|| "blood_run: falta 'file'".to_string())?
            .to_string();
        let bin = self
            .blood_bin
            .as_ref()
            .ok_or_else(|| "blood_run: compilador Blood no encontrado (instala blood o define KITSUNE_BLOOD_BIN)".to_string())?;
        let resolved = self.resolve_path(&file)?;
        let pkg = self.find_blood_package_dir(Some(&file))?;
        let rel = resolved
            .strip_prefix(&pkg)
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|_| resolved.to_string_lossy().to_string());
        let db = self.state_dir.join("blood-store");
        let mut argv: Vec<String> = vec![
            "--db".into(),
            db.to_string_lossy().to_string(),
            "run".into(),
            rel,
        ];
        if let Some(extra) = arg_str(args, "args") {
            let parts: Vec<String> = extra.split_whitespace().map(|s| s.to_string()).collect();
            if !parts.is_empty() {
                argv.push("--".into());
                argv.extend(parts);
            }
        }
        let out = run_process(bin, &argv, &pkg, Duration::from_secs(120), cancel, emitter).await;
        let mut text = out.combined();
        if !out.ok()
            && let Some(code) = out.exit_code
        {
            text.push_str(&format!("\n[blood run: exit code {code}]"));
        }
        Ok(HandlerOutcome {
            text,
            is_error: !out.ok(),
            diff: None,
            verify_passed: None,
            duration_us: out.duration_us,
            cancelled: out.cancelled,
        })
    }

    /// `skill`: índice de skills (`list`) o carga del SKILL.md completo (`load`).
    fn run_skill(&self, args: &Value) -> Result<HandlerOutcome, String> {
        let action = arg_str(args, "action").unwrap_or("list");
        match action {
            "list" => {
                let entries = crate::skills::load_skills(&self.workspace, &self.state_dir);
                if entries.is_empty() {
                    return Ok(ok_text(
                        "No hay skills definidas en .kitsune/skills, .skills, .claude/skills ni en el directorio global."
                            .to_string(),
                    ));
                }
                let catalog = crate::skills::catalog_prompt(&entries);
                let mut text = String::from(
                    "Skills disponibles (usa skill action=load name=<nombre> para cargar una):\n",
                );
                text.push_str(catalog.trim());
                let mut problems: Vec<String> = Vec::new();
                for (meta, _body) in &entries {
                    for problem in &meta.problems {
                        problems.push(format!("- {}: {}", meta.name, problem));
                    }
                }
                if !problems.is_empty() {
                    text.push_str("\n\nAvisos:\n");
                    text.push_str(&problems.join("\n"));
                }
                Ok(ok_text(text))
            }
            "load" => {
                let name = arg_str(args, "name").ok_or_else(|| {
                    "skill: falta 'name' para action=load (usa action=list para ver las skills disponibles)"
                        .to_string()
                })?;
                let Some((meta, body)) =
                    crate::skills::read_skill(&self.workspace, &self.state_dir, name)
                else {
                    return Err(format!(
                        "Skill '{name}' no encontrada. Usa skill action=list para ver las disponibles."
                    ));
                };
                let mut text: String = body.chars().take(MAX_SKILL_BODY_CHARS).collect();
                if body.chars().count() > MAX_SKILL_BODY_CHARS {
                    text.push_str("\n… [skill truncada a 16k caracteres]");
                }
                if !meta.problems.is_empty() {
                    text.push_str("\n\nAvisos: ");
                    text.push_str(&meta.problems.join("; "));
                }
                Ok(ok_text(text))
            }
            other => Err(format!(
                "skill: action desconocida '{other}' (usa 'list' o 'load')"
            )),
        }
    }

    /// `memory`: consulta o modifica la memoria persistente (proyecto/global/usuario).
    fn run_memory(&self, args: &Value) -> Result<HandlerOutcome, String> {
        let action = arg_str(args, "action").unwrap_or("list");
        match action {
            "list" => {
                let items = crate::memory::list_memory(&self.workspace, &self.state_dir);
                if items.is_empty() {
                    return Ok(ok_text("Sin recuerdos guardados.".to_string()));
                }
                Ok(ok_text(format_memory_items(&items)))
            }
            "search" => {
                let query = arg_str(args, "query")
                    .ok_or_else(|| "memory: falta 'query' para action=search".to_string())?;
                let items = crate::memory::list_memory(&self.workspace, &self.state_dir);
                let matches = crate::memory::search_memory(&items, query);
                if matches.is_empty() {
                    return Ok(ok_text(format!(
                        "Sin recuerdos que coincidan con '{query}'."
                    )));
                }
                Ok(ok_text(format_memory_items(&matches)))
            }
            "add" => {
                let text = arg_str(args, "text")
                    .ok_or_else(|| "memory: falta 'text' para action=add".to_string())?;
                let scope = arg_str(args, "scope").unwrap_or("proyecto");
                let item = crate::memory::add_memory(
                    &self.workspace,
                    &self.state_dir,
                    scope,
                    text,
                    "agente",
                )?;
                Ok(ok_text(format!(
                    "Recuerdo guardado (id: {}, scope: {}).",
                    item.id, item.scope
                )))
            }
            "forget" => {
                let id = arg_str(args, "id")
                    .ok_or_else(|| "memory: falta 'id' para action=forget".to_string())?;
                if crate::memory::forget_by_id(&self.workspace, &self.state_dir, id)? {
                    Ok(ok_text("Recuerdo olvidado.".to_string()))
                } else {
                    Err(format!(
                        "No se encontró un recuerdo con id '{id}'. Usa memory action=list para ver los ids."
                    ))
                }
            }
            other => Err(format!(
                "memory: action desconocida '{other}' (usa 'list', 'search', 'add' o 'forget')"
            )),
        }
    }

    /// `propose_learning`: registra una propuesta (sin aplicarla) para que el
    /// usuario la apruebe o rechace en Ajustes → Memoria y aprendizaje.
    fn run_propose_learning(&self, args: &Value) -> Result<HandlerOutcome, String> {
        let kind_raw = arg_str(args, "kind")
            .ok_or_else(|| "propose_learning: falta 'kind' ('skill' o 'memory')".to_string())?;
        let kind_lower = kind_raw.to_ascii_lowercase();
        let proposal_kind = match kind_lower.as_str() {
            "skill" => crate::proposals::ProposalKind::Skill,
            "memory" => crate::proposals::ProposalKind::Memory,
            other => {
                return Err(format!(
                    "propose_learning: kind inválido '{other}' (usa 'skill' o 'memory')"
                ));
            }
        };
        let name = arg_str(args, "name")
            .ok_or_else(|| "propose_learning: falta 'name'".to_string())?
            .to_string();
        let description = arg_str(args, "description")
            .ok_or_else(|| "propose_learning: falta 'description'".to_string())?
            .to_string();
        let when_to_use = arg_str(args, "when_to_use").unwrap_or("").to_string();
        let mut body = arg_str(args, "body").unwrap_or("").to_string();
        if matches!(&proposal_kind, crate::proposals::ProposalKind::Memory)
            && body.trim().is_empty()
        {
            body = description.clone();
        }
        let scope_raw = arg_str(args, "scope").unwrap_or("proyecto");
        let scope = match scope_raw {
            "proyecto" | "global" => scope_raw.to_string(),
            other => {
                return Err(format!(
                    "propose_learning: scope inválido '{other}' (usa 'proyecto' o 'global')"
                ));
            }
        };
        let proposal = crate::proposals::Proposal {
            id: String::new(),
            kind: proposal_kind,
            name,
            description,
            when_to_use,
            body,
            scope,
            source: "agente".into(),
            created_at: 0,
            session_id: String::new(),
            turn_id: 0,
            evidence: Vec::new(),
            warnings: Vec::new(),
            status: "pending".into(),
        };
        let submitted = crate::proposals::submit(&self.state_dir, &self.workspace, proposal)?;
        let kind_label = match &submitted.kind {
            crate::proposals::ProposalKind::Skill => "skill",
            crate::proposals::ProposalKind::Memory => "memory",
        };
        Ok(ok_text(format!(
            "Propuesta de {kind_label} '{}' registrada (id: {}) y pendiente de aprobación en Ajustes → Memoria y aprendizaje.",
            submitted.name, submitted.id
        )))
    }
}

/// Presupuesto máximo (en caracteres) del cuerpo de una skill cargada con `skill load`.
const MAX_SKILL_BODY_CHARS: usize = 16_000;

fn ok_text(text: String) -> HandlerOutcome {
    HandlerOutcome {
        text,
        is_error: false,
        diff: None,
        verify_passed: None,
        duration_us: 0,
        cancelled: false,
    }
}

fn format_memory_items(items: &[crate::memory::MemoryItem]) -> String {
    let mut out = String::new();
    for item in items {
        out.push_str(&format!(
            "[{}] {} (id: {})\n",
            item.scope, item.text, item.id
        ));
    }
    out.trim_end().to_string()
}

/// Prefijo del wrapper de PowerShell. Usa `Continue` (no `Stop`) porque en
/// Windows PowerShell 5.1 el stderr de un ejecutable nativo (`node`, `npm`,
/// `taskkill`...) se convierte en error terminante al redirigirlo (`2>&1`,
/// `2>$null`), abortando el resto del script y ocultando el error real. El
/// código de salida se propaga al final con `$LASTEXITCODE`/`$?` (ver
/// [`normalize_shell_command_for`]).
const POWERSHELL_ERROR_PREFIX: &str = "$ErrorActionPreference = 'Continue'; ";
const POWERSHELL_UTF8_PREAMBLE: &str = "$ProgressPreference = 'SilentlyContinue'; try { [Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false); $OutputEncoding = [Console]::OutputEncoding } catch { $OutputEncoding = [System.Text.UTF8Encoding]::new($false) }; ";

/// Limpia el ruido `#< CLIXML ...` que PowerShell escribe en stderr cuando se
/// redirige (registros de progreso, etc.) y extrae el texto legible de los
/// errores/avisos serializados, conservando la salida normal previa.
fn clean_powershell_output(text: &str) -> String {
    let Some(pos) = text.find("#< CLIXML") else {
        return text.to_string();
    };
    let prefix = text[..pos].trim_end();
    let clixml = &text[pos + "#< CLIXML".len()..];
    let mut extra: Vec<String> = Vec::new();
    let mut rest = clixml;
    while let Some(start) = rest.find("<S S=\"") {
        let after = &rest[start + 6..];
        let Some(quote) = after.find('"') else {
            break;
        };
        let kind = &after[..quote];
        let Some(gt) = after.find('>') else {
            break;
        };
        let body_start = gt + 1;
        let Some(end) = after[body_start..].find("</S>") else {
            break;
        };
        let body = &after[body_start..body_start + end];
        if kind == "Error" || kind == "Warning" {
            let decoded = body
                .replace("_x000D__x000A_", "\n")
                .replace("_x000D_", "")
                .replace("_x000A_", "\n")
                .replace("&lt;", "<")
                .replace("&gt;", ">")
                .replace("&amp;", "&");
            let trimmed = decoded.trim();
            if !trimmed.is_empty() {
                extra.push(trimmed.to_string());
            }
        }
        rest = &after[body_start + end + 4..];
    }
    let mut out = String::new();
    if !prefix.trim().is_empty() {
        out.push_str(prefix.trim_end());
    }
    if !extra.is_empty() {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&extra.join("\n"));
    }
    out.trim_end().to_string()
}

/// Construye el script final de PowerShell: garantiza `$ErrorActionPreference`
/// una sola vez y configura salida UTF-8 antes de ejecutar el comando
/// normalizado. El `try/catch` evita que un host sin consola asociada rompa la
/// ejecución al asignar `[Console]::OutputEncoding`.
fn powershell_script(normalized_command: &str) -> String {
    let normalized_command = normalized_command.trim_start();
    if let Some(rest) = normalized_command.strip_prefix(POWERSHELL_ERROR_PREFIX) {
        format!("{POWERSHELL_ERROR_PREFIX}{POWERSHELL_UTF8_PREAMBLE}{rest}")
    } else if normalized_command.starts_with("$ErrorActionPreference") {
        format!("{POWERSHELL_UTF8_PREAMBLE}{normalized_command}")
    } else {
        format!("{POWERSHELL_ERROR_PREFIX}{POWERSHELL_UTF8_PREAMBLE}{normalized_command}")
    }
}

/// Recorta `text` a `max` caracteres añadiendo elipsis si se excede.
fn truncate_for_tool(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push('…');
    out
}

/// Lee el final legible de un archivo de log (máx. 8 000 caracteres).
fn read_log_tail(path: &Path) -> String {
    let Ok(bytes) = std::fs::read(path) else {
        return String::new();
    };
    let text = String::from_utf8_lossy(&bytes);
    let text = text.trim_end();
    let count = text.chars().count();
    if count > 8_000 {
        text.chars().skip(count - 8_000).collect()
    } else {
        text.to_string()
    }
}

/// Escapa un comando para `sh -c '...'` (Unix).
fn shell_single_quote(command: &str) -> String {
    format!("'{}'", command.replace('\'', "'\\''"))
}

/// Codifica `text` como UTF-16LE y luego en base64 estándar (formato que espera
/// `powershell.exe -EncodedCommand`).
fn encode_utf16le_base64(text: &str) -> String {
    let mut bytes: Vec<u8> = Vec::with_capacity(text.len().saturating_mul(2));
    for unit in text.encode_utf16() {
        bytes.push((unit & 0xFF) as u8);
        bytes.push((unit >> 8) as u8);
    }
    base64_encode(&bytes)
}

/// Codificador base64 mínimo (sin dependencias externas).
fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk.first().copied().unwrap_or(0));
        let b1 = u32::from(chunk.get(1).copied().unwrap_or(0));
        let b2 = u32::from(chunk.get(2).copied().unwrap_or(0));
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Normaliza un comando estilo bash a Windows PowerShell 5.1 en Windows;
/// en otros sistemas operativos lo devuelve tal cual.
fn normalize_shell_command(command: &str) -> String {
    normalize_shell_command_for(command, cfg!(target_os = "windows"))
}

/// Tramos de `command` que son código "normal": fuera de comillas simples o
/// dobles, here-strings de PowerShell (`@'...'@` / `@"..."@`) y comentarios
/// (`# ...`, `<# ... #>`). Los índices son límites de bytes válidos de `str`.
fn shell_code_spans(command: &str) -> Vec<(usize, usize)> {
    let bytes = command.as_bytes();
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut code_start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let skip_until = match bytes[i] {
            b'@' if i + 1 < bytes.len() && matches!(bytes[i + 1], b'\'' | b'"') => {
                Some(skip_powershell_here_string(bytes, i))
            }
            b'\'' => Some(skip_single_quoted(bytes, i)),
            b'"' => Some(skip_double_quoted(bytes, i)),
            b'#' => Some(skip_line_comment(bytes, i)),
            b'<' if i + 1 < bytes.len() && bytes[i + 1] == b'#' => {
                Some(skip_block_comment(bytes, i))
            }
            _ => None,
        };
        if let Some(next) = skip_until {
            if code_start < i {
                spans.push((code_start, i));
            }
            i = next;
            code_start = i;
        } else {
            i += 1;
        }
    }
    if code_start < bytes.len() {
        spans.push((code_start, bytes.len()));
    }
    spans
}

fn skip_powershell_here_string(bytes: &[u8], start: usize) -> usize {
    // `start` apunta a `@` y `start + 1` a la comilla (' o ").
    let quote = bytes[start + 1];
    let mut j = start + 2;
    while j + 1 < bytes.len() {
        if bytes[j] == quote && bytes[j + 1] == b'@' {
            return j + 2;
        }
        j += 1;
    }
    bytes.len()
}

fn skip_single_quoted(bytes: &[u8], start: usize) -> usize {
    let mut j = start + 1;
    while j < bytes.len() {
        if bytes[j] == b'\'' {
            // `''` es una comilla escapada (PowerShell y concatenación bash).
            if j + 1 < bytes.len() && bytes[j + 1] == b'\'' {
                j += 2;
                continue;
            }
            return j + 1;
        }
        j += 1;
    }
    bytes.len()
}

fn skip_double_quoted(bytes: &[u8], start: usize) -> usize {
    let mut j = start + 1;
    while j < bytes.len() {
        match bytes[j] {
            // En PowerShell el escape es el acento grave; la barra invertida
            // es literal (p. ej. rutas `"C:\tmp\"`), así que no se escapa.
            b'`' if j + 1 < bytes.len() => j += 2,
            b'"' => {
                // `""` es una comilla escapada en PowerShell.
                if j + 1 < bytes.len() && bytes[j + 1] == b'"' {
                    j += 2;
                } else {
                    return j + 1;
                }
            }
            _ => j += 1,
        }
    }
    bytes.len()
}

fn skip_line_comment(bytes: &[u8], start: usize) -> usize {
    let mut j = start + 1;
    while j < bytes.len() && bytes[j] != b'\n' {
        j += 1;
    }
    j
}

fn skip_block_comment(bytes: &[u8], start: usize) -> usize {
    let mut j = start + 2;
    while j + 1 < bytes.len() {
        if bytes[j] == b'#' && bytes[j + 1] == b'>' {
            return j + 2;
        }
        j += 1;
    }
    bytes.len()
}

/// `true` si `command` contiene `<<` en código (no en comillas, here-strings ni
/// comentarios), señal de heredoc/here-string bash no soportado en PowerShell.
fn contains_bash_heredoc(command: &str) -> bool {
    contains_unquoted(command, "<<")
}

/// `true` si `operator` aparece en código (fuera de comillas/here-strings/comentarios).
fn contains_unquoted(command: &str, operator: &str) -> bool {
    shell_code_spans(command)
        .iter()
        .any(|&(start, end)| command[start..end].contains(operator))
}

/// Traduce redirecciones bash a `/dev/null` en código a `$null` de PowerShell
/// (p. ej. `2>/dev/null` → `2>$null`). Respeta comillas y here-strings.
fn translate_dev_null(command: &str) -> String {
    const DEV_NULL: &str = "/dev/null";
    let mut out = String::with_capacity(command.len() + 8);
    let mut last = 0usize;
    for (start, end) in shell_code_spans(command) {
        out.push_str(&command[last..start]);
        let span = &command[start..end];
        let bytes = span.as_bytes();
        let mut j = 0usize;
        let mut seg_start = 0usize;
        while j < bytes.len() {
            if bytes[j..].starts_with(DEV_NULL.as_bytes()) {
                let mut k = j;
                while k > 0 && matches!(bytes[k - 1], b' ' | b'\t') {
                    k -= 1;
                }
                if k > 0 && bytes[k - 1] == b'>' {
                    out.push_str(&span[seg_start..j]);
                    out.push_str("$null");
                    j += DEV_NULL.len();
                    seg_start = j;
                    continue;
                }
            }
            j += 1;
        }
        out.push_str(&span[seg_start..]);
        last = end;
    }
    out.push_str(&command[last..]);
    out
}

/// Versión testeable de [`normalize_shell_command`] con el SO como parámetro.
fn normalize_shell_command_for(command: &str, is_windows: bool) -> String {
    if !is_windows {
        return command.to_string();
    }
    let command = translate_dev_null(command);
    let parts = split_top_level_and(&command);
    let mut outputs: Vec<String> = Vec::with_capacity(parts.len());
    for part in parts {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(transformed) = transform_shell_segment(trimmed) {
            outputs.push(transformed);
        } else {
            outputs.push(trimmed.to_string());
        }
    }
    if outputs.is_empty() {
        return command;
    }
    // En Windows se envuelve SIEMPRE (aunque sea un único segmento sin
    // transformar) para que los errores de cmdlets y de ejecutables nativos
    // devuelvan exit code != 0 sin abortar la salida por stderr redirigido.
    let mut out = String::from("$ErrorActionPreference = 'Continue'; $global:LASTEXITCODE = 0; ");
    out.push_str(&outputs.join(
        "; $__kitsune_ok = $?; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }; if (-not $__kitsune_ok) { exit 1 }; ",
    ));
    // Captura `$?` antes de evaluar el `if` (evaluar el condicional lo
    // sobrescribe) y prioriza el código exacto del ejecutable nativo.
    out.push_str(
        "; $__kitsune_ok = $?; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }; if (-not $__kitsune_ok) { exit 1 }",
    );
    out
}

/// Divide por `&&` a nivel superior (fuera de comillas simples/dobles y paréntesis).
fn split_top_level_and(command: &str) -> Vec<&str> {
    let bytes = command.as_bytes();
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut quote: Option<u8> = None;
    let mut depth = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) => {
                if b == q {
                    quote = None;
                }
            }
            None => match b {
                b'\'' | b'"' => quote = Some(b),
                b'(' => depth += 1,
                b')' => depth = depth.saturating_sub(1),
                b'&' if depth == 0 && i + 1 < bytes.len() && bytes[i + 1] == b'&' => {
                    out.push(&command[start..i]);
                    i += 2;
                    start = i;
                    continue;
                }
                _ => {}
            },
        }
        i += 1;
    }
    out.push(&command[start..]);
    out
}

/// Primer token separado por espacios y el resto sin espacios iniciales.
fn split_first_word(input: &str) -> Option<(&str, &str)> {
    let trimmed = input.trim_start();
    if trimmed.is_empty() {
        return None;
    }
    let end = trimmed.find(char::is_whitespace).unwrap_or(trimmed.len());
    let (word, rest) = trimmed.split_at(end);
    Some((word, rest.trim_start()))
}

/// Transforma al inicio de un segmento las formas bash habituales; `None` si
/// el segmento no cambia.
fn transform_shell_segment(segment: &str) -> Option<String> {
    let (cmd, rest) = split_first_word(segment)?;
    if cmd.eq_ignore_ascii_case("mkdir") {
        return transform_mkdir(rest);
    }
    if cmd.eq_ignore_ascii_case("rm") {
        return transform_rm(rest);
    }
    if cmd.eq_ignore_ascii_case("touch") {
        let rest = rest.trim();
        if rest.is_empty() || rest.starts_with('-') {
            return None;
        }
        return Some(format!("New-Item -ItemType File -Force -Path {rest}"));
    }
    if cmd.eq_ignore_ascii_case("export") {
        return transform_export(rest);
    }
    None
}

fn transform_mkdir(rest: &str) -> Option<String> {
    let mut current = rest;
    loop {
        let (word, after) = split_first_word(current)?;
        if word.starts_with('-') {
            let lower = word.to_ascii_lowercase();
            let allowed = lower == "--parents"
                || (lower.len() > 1 && lower[1..].chars().all(|c| c == 'p' || c == 'v'));
            if !allowed {
                return None;
            }
            current = after;
        } else {
            break;
        }
    }
    let path = current.trim();
    if path.is_empty() {
        return None;
    }
    Some(format!("New-Item -ItemType Directory -Force -Path {path}"))
}

fn transform_rm(rest: &str) -> Option<String> {
    let mut current = rest;
    let mut flags: Vec<String> = Vec::new();
    while let Some((word, after)) = split_first_word(current) {
        if word.starts_with('-') && word.len() > 1 {
            flags.push(word.to_ascii_lowercase());
            current = after;
        } else {
            break;
        }
    }
    let flag_refs: Vec<&str> = flags.iter().map(String::as_str).collect();
    let (recurse, force) = match flag_refs.as_slice() {
        ["-rf"] | ["-fr"] | ["-r", "-f"] | ["-f", "-r"] => (true, true),
        ["-r"] => (true, false),
        ["-f"] => (false, true),
        _ => return None,
    };
    let path = current.trim();
    if path.is_empty() {
        return None;
    }
    let mut parts: Vec<&str> = vec!["Remove-Item"];
    if recurse {
        parts.push("-Recurse");
    }
    if force {
        parts.push("-Force");
    }
    parts.push("-ErrorAction");
    parts.push("SilentlyContinue");
    parts.push("-Path");
    Some(format!("{} {path}", parts.join(" ")))
}

fn is_env_key(key: &str) -> bool {
    let mut chars = key.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn transform_export(rest: &str) -> Option<String> {
    let rest = rest.trim();
    if rest.is_empty() {
        return None;
    }
    let eq = rest.find('=')?;
    let key = &rest[..eq];
    if !is_env_key(key) {
        return None;
    }
    let raw_value = (rest[eq + 1..]).trim();
    let inner = if raw_value.is_empty() {
        ""
    } else {
        let bytes = raw_value.as_bytes();
        let quote = bytes[0];
        if quote == b'\'' || quote == b'"' {
            if bytes.len() < 2 || bytes[bytes.len() - 1] != quote {
                return None;
            }
            &raw_value[1..bytes.len() - 1]
        } else {
            if raw_value
                .chars()
                .any(|c| c.is_whitespace() || c == '\'' || c == '"')
            {
                return None;
            }
            raw_value
        }
    };
    let escaped = inner.replace('\'', "''");
    Some(format!("$env:{key} = '{escaped}'"))
}

fn slugify_project_name(raw: &str) -> String {
    let mut out = String::new();
    let mut pending_dash = false;
    for ch in raw.trim().to_lowercase().chars() {
        let mapped = match ch {
            'á' | 'à' | 'ä' | 'â' | 'ã' | 'å' => Some('a'),
            'é' | 'è' | 'ë' | 'ê' => Some('e'),
            'í' | 'ì' | 'ï' | 'î' => Some('i'),
            'ó' | 'ò' | 'ö' | 'ô' | 'õ' => Some('o'),
            'ú' | 'ù' | 'ü' | 'û' => Some('u'),
            'ñ' => Some('n'),
            'ç' => Some('c'),
            'ý' | 'ÿ' => Some('y'),
            'ß' => Some('s'),
            _ => None,
        };
        let ascii = mapped.unwrap_or(ch);
        if ascii.is_ascii_alphanumeric() {
            if pending_dash && !out.is_empty() {
                out.push('-');
            }
            pending_dash = false;
            out.push(ascii);
        } else {
            pending_dash = true;
        }
    }
    if out.chars().count() > 64 {
        out = out.chars().take(64).collect();
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

fn normalize_project_parent(raw: &str) -> Result<Option<String>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let bytes = trimmed.as_bytes();
    if trimmed.starts_with('/')
        || trimmed.starts_with('\\')
        || Path::new(trimmed).is_absolute()
        || (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
    {
        return Err(format!(
            "create_project: parent debe ser una ruta relativa dentro del workspace: '{trimmed}'"
        ));
    }
    let unified = trimmed.replace('\\', "/");
    let unified = unified.trim_end_matches('/');
    if unified.is_empty() {
        return Err(format!("create_project: parent inválido '{trimmed}'"));
    }
    if unified == "." {
        return Ok(None);
    }
    let mut parts: Vec<&str> = Vec::new();
    for segment in unified.split('/') {
        let lower = segment.to_ascii_lowercase();
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(format!("create_project: parent inválido '{trimmed}'"));
        }
        if lower == ".git" || lower == ".kitsune" {
            return Err(format!(
                "create_project: parent en ruta protegida '{segment}' no permitido"
            ));
        }
        if segment.contains(':') {
            return Err(format!("create_project: parent inválido '{trimmed}'"));
        }
        parts.push(segment);
    }
    if parts.is_empty() {
        return Ok(None);
    }
    Ok(Some(parts.join("/")))
}

fn arg_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn arg_u64(args: &Value, key: &str) -> Option<u64> {
    match args.get(key) {
        Some(Value::Number(n)) => n
            .as_u64()
            .or_else(|| n.as_i64().filter(|v| *v >= 0).map(|v| v as u64)),
        Some(Value::String(s)) => s.trim().parse::<u64>().ok(),
        _ => None,
    }
}

fn arg_usize(args: &Value, key: &str) -> Option<usize> {
    arg_u64(args, key).map(|value| usize::try_from(value).unwrap_or(usize::MAX))
}

fn path_has_parent_segment(raw: &str) -> bool {
    raw.split(['/', '\\']).any(|segment| segment == "..")
}

fn arg_bool(args: &Value, key: &str) -> Option<bool> {
    match args.get(key) {
        Some(Value::Bool(b)) => Some(*b),
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "si" => Some(true),
            "false" | "0" | "no" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                let can_pop = matches!(out.components().next_back(), Some(Component::Normal(_)));
                if can_pop {
                    out.pop();
                } else {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn diff_stats(before: &str, after: &str) -> (usize, usize) {
    let b: Vec<&str> = before.lines().collect();
    let a: Vec<&str> = after.lines().collect();
    let mut prefix = 0usize;
    while prefix < b.len() && prefix < a.len() && b[prefix] == a[prefix] {
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix < b.len().saturating_sub(prefix)
        && suffix < a.len().saturating_sub(prefix)
        && b[b.len() - 1 - suffix] == a[a.len() - 1 - suffix]
    {
        suffix += 1;
    }
    let removed = b.len().saturating_sub(prefix + suffix);
    let added = a.len().saturating_sub(prefix + suffix);
    (added, removed)
}

fn format_map_json(value: &Value, query: Option<&str>, limit: usize) -> String {
    let mut out = String::new();
    let outline = value
        .get("outline")
        .and_then(|v| v.as_array())
        .cloned()
        .or_else(|| value.get("sigs").and_then(|v| v.as_array()).cloned())
        .unwrap_or_default();
    let mut shown = 0usize;
    let mut omitted = 0usize;
    let mut current_file = String::new();
    for item in &outline {
        let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let file = item
            .get("file")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .replace('\\', "/");
        let kind = item.get("kind").and_then(|v| v.as_str()).unwrap_or("");
        let sig = item.get("sig").and_then(|v| v.as_str()).unwrap_or(name);
        if let Some(q) = query {
            let hay = format!("{file} {name} {sig}").to_ascii_lowercase();
            if !hay.contains(q) {
                continue;
            }
        }
        if shown >= limit {
            omitted += 1;
            continue;
        }
        if file != current_file {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&format!("{file}:\n"));
            current_file = file;
        }
        let sig_short: String = sig.chars().take(140).collect();
        let cc = item.get("cc").and_then(|v| v.as_u64());
        let callers = item.get("callers").and_then(|v| v.as_u64());
        let extra = match (cc, callers) {
            (Some(cc), Some(callers)) if cc >= 8 || callers >= 4 => {
                format!("  [cc={cc} callers={callers}]")
            }
            _ => String::new(),
        };
        let kind_marker = if kind.is_empty() {
            String::new()
        } else {
            format!("{kind} ")
        };
        out.push_str(&format!("  {kind_marker}{sig_short}{extra}\n"));
        shown += 1;
    }
    if shown == 0 {
        out.push_str("(sin símbolos para el filtro)\n");
    }
    if omitted > 0 {
        out.push_str(&format!(
            "… +{omitted} símbolos omitidos; afina query o limita path.\n"
        ));
    }
    let deps = value.get("deps").and_then(|v| v.as_array());
    if let Some(deps) = deps
        && !deps.is_empty()
    {
        out.push_str("\n# dependencias\n");
        for dep in deps.iter().take(40) {
            match dep {
                Value::String(s) => out.push_str(&format!("{s}\n")),
                Value::Object(_) => {
                    let from = dep
                        .get("from")
                        .or_else(|| dep.get("source"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("?");
                    let to = dep
                        .get("to")
                        .or_else(|| dep.get("target"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("?");
                    out.push_str(&format!("{from} -> {to}\n"));
                }
                _ => {}
            }
        }
    }
    let cycles = value.get("cycles").and_then(|v| v.as_array());
    if let Some(cycles) = cycles
        && !cycles.is_empty()
    {
        out.push_str("\n# ciclos\n");
        for cycle in cycles.iter().take(10) {
            out.push_str(&format!("{}\n", cycle));
        }
    }
    let hotspots = value.get("hotspots").and_then(|v| v.as_array());
    if let Some(hotspots) = hotspots
        && !hotspots.is_empty()
    {
        out.push_str("\n# hotspots\n");
        for h in hotspots.iter().take(15) {
            if let Some(obj) = h.as_object() {
                let name = obj.get("name").and_then(|v| v.as_str()).unwrap_or("?");
                let file = obj.get("file").and_then(|v| v.as_str()).unwrap_or("");
                let score = obj
                    .get("score")
                    .or_else(|| obj.get("cc"))
                    .map(|v| v.to_string())
                    .unwrap_or_default();
                out.push_str(&format!("{file}:{name} ({score})\n"));
            } else {
                out.push_str(&format!("{h}\n"));
            }
        }
    }
    out.trim_end().to_string()
}

fn format_rg_json(stdout: &str, limit: usize) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    for line in stdout.lines() {
        if count >= limit {
            break;
        }
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if value.get("type").and_then(|v| v.as_str()) != Some("match") {
            continue;
        }
        let Some(data) = value.get("data") else {
            continue;
        };
        let path = data
            .get("path")
            .and_then(|p| p.get("text").and_then(|t| t.as_str()))
            .unwrap_or("?")
            .replace('\\', "/");
        let line_no = data
            .get("line_number")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let text = data
            .get("lines")
            .and_then(|l| l.get("text").and_then(|t| t.as_str()))
            .unwrap_or("")
            .trim_end();
        out.push_str(&format!("{path}:{line_no}:{text}\n"));
        count += 1;
    }
    out
}

fn kill_pid(pid: Option<u32>) {
    let Some(pid) = pid else {
        return;
    };
    let mut cmd = std::process::Command::new(if cfg!(target_os = "windows") {
        "taskkill"
    } else {
        "kill"
    });
    if cfg!(target_os = "windows") {
        cmd.args(["/PID", &pid.to_string(), "/T", "/F"]);
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt as _;
            cmd.creation_flags(0x0800_0000);
        }
    } else {
        cmd.args(["-9", &pid.to_string()]);
    }
    cmd.stdout(Stdio::null()).stderr(Stdio::null());
    let _ = cmd.status();
}

/// Registro de procesos en segundo plano lanzados con `background: true`.
/// Permite listarlos y matarlos desde las herramientas `process_list` /
/// `process_kill`. Solo se guardan metadatos (no el `Child`, que no es
/// `Sync`), por lo que el estado vivo/muerto se consulta con una sonda ligera.
#[derive(Clone, Debug)]
struct BackgroundProcess {
    /// Comando recortado para la píldora/logs (máx. ~200 caracteres).
    command: String,
    log_stdout: PathBuf,
    log_stderr: PathBuf,
    started_at_ms: u64,
}

static BACKGROUND_PROCESSES: OnceLock<Mutex<HashMap<u32, BackgroundProcess>>> = OnceLock::new();

fn background_registry() -> &'static Mutex<HashMap<u32, BackgroundProcess>> {
    BACKGROUND_PROCESSES.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Consulta si un pid sigue vivo sin enviarle señal.
/// Windows: `tasklist /FI "PID eq <pid>" /FO CSV /NH` (salida vacía = muerto).
/// Unix: `kill -0 <pid>` (exit 0 = vivo).
fn is_process_alive(pid: u32) -> bool {
    if cfg!(target_os = "windows") {
        let output = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output();
        match output {
            Ok(out) => {
                let text = String::from_utf8_lossy(&out.stdout);
                // Una línea CSV por proceso: "Image Name","PID",...
                text.lines()
                    .any(|line| line.contains(&format!("\"{pid}\",")))
            }
            _ => false,
        }
    } else {
        match std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .status()
        {
            Ok(status) => status.success(),
            _ => false,
        }
    }
}

/// Allowlist estricta de variables de entorno para procesos hijos.
/// Comparación insensible a mayúsculas/minúsculas (Windows); se conserva el
/// nombre y el valor originales. No incluye tokens, claves ni variables
/// `KITSUNE_*` de configuración.
const COMMAND_ENV_ALLOWLIST: &[&str] = &[
    // Sistema y rutas (Windows)
    "PATH",
    "PATHEXT",
    "SYSTEMROOT",
    "WINDIR",
    "COMSPEC",
    "SYSTEMDRIVE",
    "TEMP",
    "TMP",
    "USERPROFILE",
    "HOMEDRIVE",
    "HOMEPATH",
    "APPDATA",
    "LOCALAPPDATA",
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    "COMMONPROGRAMFILES",
    "COMMONPROGRAMFILES(X86)",
    "PROGRAMDATA",
    "ALLUSERSPROFILE",
    "PUBLIC",
    "PSMODULEPATH",
    "OS",
    "PROCESSOR_ARCHITECTURE",
    "PROCESSOR_IDENTIFIER",
    "PROCESSOR_LEVEL",
    "PROCESSOR_REVISION",
    "NUMBER_OF_PROCESSORS",
    "USERNAME",
    "COMPUTERNAME",
    "USERDOMAIN",
    "USERDOMAIN_ROAMINGPROFILE",
    "SESSIONNAME",
    // Sistema y rutas (Unix)
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TERM",
    "TMPDIR",
    // Toolchains de compilación (Rust/Cargo/Blood)
    "CARGO_HOME",
    "RUSTUP_HOME",
    "RUSTUP_TOOLCHAIN",
    "CARGO_TARGET_DIR",
    "RUST_BACKTRACE",
];

/// Subcadenas prohibidas siempre, aunque una variable apareciera por error en
/// la allowlist (defensa en profundidad).
fn is_sensitive_env_name(upper_name: &str) -> bool {
    [
        "KEY",
        "TOKEN",
        "SECRET",
        "PASSWORD",
        "CREDENTIAL",
        "AUTH",
        "COOKIE",
    ]
    .iter()
    .any(|needle| upper_name.contains(needle))
}

fn sanitized_command_env_pairs<I>(vars: I) -> Vec<(String, String)>
where
    I: IntoIterator<Item = (String, String)>,
{
    let mut out: Vec<(String, String)> = Vec::new();
    for (key, value) in vars {
        let upper = key.to_ascii_uppercase();
        if is_sensitive_env_name(&upper) {
            continue;
        }
        if COMMAND_ENV_ALLOWLIST.contains(&upper.as_str()) {
            out.push((key, value));
        }
    }
    out
}

fn sanitized_process_env() -> Vec<(String, String)> {
    let vars = std::env::vars_os().filter_map(|(key, value)| {
        let key = key.into_string().ok()?;
        let value = value.into_string().ok()?;
        Some((key, value))
    });
    sanitized_command_env_pairs(vars)
}

fn sanitize_command_env(cmd: &mut Command) {
    cmd.env_clear();
    for (key, value) in sanitized_process_env() {
        cmd.env(key, value);
    }
}

fn sanitize_std_command_env(cmd: &mut std::process::Command) {
    cmd.env_clear();
    for (key, value) in sanitized_process_env() {
        cmd.env(key, value);
    }
}

async fn read_stream<R: AsyncRead + Unpin + Send + 'static>(
    reader: Option<R>,
    stream: OutputStream,
    emitter: Option<OutputEmitter>,
) -> (String, bool) {
    let Some(mut reader) = reader else {
        return (String::new(), false);
    };
    let mut collected: Vec<u8> = Vec::new();
    let mut pending: Vec<u8> = Vec::new();
    let mut emitted = 0usize;
    let mut truncated = false;
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) => break,
            Ok(n) => {
                let remaining = MAX_CAPTURE_BYTES.saturating_sub(collected.len());
                let take = remaining.min(n);
                collected.extend_from_slice(&chunk[..take]);
                // Si sobraron bytes de este chunk, la captura se truncó.
                if n > take {
                    truncated = true;
                }
                pending.extend_from_slice(&chunk[..n]);
                while let Some(pos) = pending.iter().position(|byte| *byte == b'\n') {
                    let line_bytes: Vec<u8> = pending.drain(..=pos).collect();
                    if emitted < MAX_EMITTED_LINES {
                        if let Some(em) = &emitter {
                            let line = String::from_utf8_lossy(&line_bytes).into_owned();
                            em.emit(stream, line);
                        }
                        emitted += 1;
                    }
                }
                if pending.len() > 4096 {
                    if emitted < MAX_EMITTED_LINES {
                        if let Some(em) = &emitter {
                            let line = String::from_utf8_lossy(&pending).into_owned();
                            em.emit(stream, line);
                        }
                        emitted += 1;
                    }
                    pending.clear();
                }
            }
            Err(_) => break,
        }
    }
    if !pending.is_empty()
        && emitted < MAX_EMITTED_LINES
        && let Some(em) = &emitter
    {
        let line = String::from_utf8_lossy(&pending).into_owned();
        em.emit(stream, line);
    }
    (String::from_utf8_lossy(&collected).into_owned(), truncated)
}

async fn run_process(
    program: &Path,
    args: &[String],
    cwd: &Path,
    timeout: Duration,
    cancel: &CancelFlag,
    emitter: Option<&OutputEmitter>,
) -> ProcessOutput {
    let start = Instant::now();
    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    sanitize_command_env(&mut cmd);
    #[cfg(target_os = "windows")]
    {
        cmd.creation_flags(0x0800_0000);
    }

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            return ProcessOutput {
                stdout: String::new(),
                stderr: String::new(),
                exit_code: None,
                duration_us: start.elapsed().as_micros() as u64,
                cancelled: false,
                timed_out: false,
                spawn_error: Some(format!("no se pudo iniciar '{}': {err}", program.display())),
                truncated: false,
            };
        }
    };

    let emitter_clone = emitter.cloned();
    let mut out_task = tokio::spawn(read_stream(
        child.stdout.take(),
        OutputStream::Stdout,
        emitter_clone.clone(),
    ));
    let mut err_task = tokio::spawn(read_stream(
        child.stderr.take(),
        OutputStream::Stderr,
        emitter_clone,
    ));

    let pid = child.id();
    let deadline = tokio::time::Instant::now() + timeout;
    let mut exit_code: Option<i32> = None;
    let mut cancelled = false;
    let mut timed_out = false;
    let mut killed = false;

    {
        let wait = child.wait();
        tokio::pin!(wait);
        let timeout = tokio::time::sleep_until(deadline);
        tokio::pin!(timeout);
        let mut cancel_tick = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_millis(50),
            Duration::from_millis(50),
        );
        cancel_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                result = &mut wait => {
                    if let Ok(status) = result {
                        exit_code = status.code();
                    }
                    break;
                }
                _ = &mut timeout => {
                    timed_out = true;
                    killed = true;
                    kill_pid(pid);
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    break;
                }
                _ = cancel_tick.tick() => {
                    if cancel.load(Ordering::Relaxed) {
                        cancelled = true;
                        killed = true;
                        kill_pid(pid);
                        tokio::time::sleep(Duration::from_millis(150)).await;
                        break;
                    }
                }
            }
        }
    }
    if killed {
        let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
    }
    let (stdout, stdout_truncated) =
        match tokio::time::timeout(Duration::from_secs(3), &mut out_task).await {
            Ok(Ok((text, truncated))) => (text, truncated),
            _ => {
                out_task.abort();
                (String::new(), false)
            }
        };
    let (stderr, stderr_truncated) =
        match tokio::time::timeout(Duration::from_secs(3), &mut err_task).await {
            Ok(Ok((text, truncated))) => (text, truncated),
            _ => {
                err_task.abort();
                (String::new(), false)
            }
        };
    ProcessOutput {
        stdout,
        stderr,
        exit_code,
        duration_us: start.elapsed().as_micros() as u64,
        cancelled,
        timed_out,
        spawn_error: None,
        truncated: stdout_truncated || stderr_truncated,
    }
}

type ResolutionKey = (
    PathBuf,
    Option<OsString>,
    Option<OsString>,
    Option<OsString>,
);

#[derive(Clone, Debug)]
struct CachedResolution {
    root_canon: PathBuf,
    blood_bin: Option<PathBuf>,
    bgrep: Option<PathBuf>,
    bfd: Option<PathBuf>,
    bjq: Option<PathBuf>,
}

fn resolution_cache() -> &'static Mutex<HashMap<ResolutionKey, CachedResolution>> {
    static RESOLVED: OnceLock<Mutex<HashMap<ResolutionKey, CachedResolution>>> = OnceLock::new();
    RESOLVED.get_or_init(|| Mutex::new(HashMap::new()))
}

fn resolution_key(workspace: &Path) -> ResolutionKey {
    (
        workspace.to_path_buf(),
        std::env::var_os("KITSUNE_BLOOD_TOOLS"),
        std::env::var_os("KITSUNE_BLOOD_BIN"),
        std::env::var_os("PATH"),
    )
}

fn cached_resolution(workspace: &Path) -> CachedResolution {
    let key = resolution_key(workspace);
    if let Some(hit) = resolution_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(&key)
        .cloned()
    {
        return hit;
    }
    let root_canon = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    let blood_bin = resolve_blood_bin(workspace);
    let tools_dir = find_tools_dir(workspace);
    let bgrep = resolve_tool(&tools_dir, "bgrep");
    let bfd = resolve_tool(&tools_dir, "bfd");
    let bjq = resolve_tool(&tools_dir, "bjq");
    let resolved = CachedResolution {
        root_canon,
        blood_bin,
        bgrep,
        bfd,
        bjq,
    };
    resolution_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(key, resolved.clone());
    resolved
}

fn exe_ancestors() -> &'static [PathBuf] {
    static EXE_ANCESTORS: OnceLock<Vec<PathBuf>> = OnceLock::new();
    EXE_ANCESTORS.get_or_init(|| {
        let mut roots = Vec::new();
        if let Ok(exe) = std::env::current_exe() {
            let mut dir = exe.parent().map(Path::to_path_buf);
            for _ in 0..5 {
                let Some(current) = dir else {
                    break;
                };
                dir = current.parent().map(Path::to_path_buf);
                roots.push(current);
            }
        }
        roots
    })
}

fn find_tools_dir(workspace: &Path) -> Option<PathBuf> {
    let triple = if cfg!(target_os = "windows") {
        if cfg!(target_arch = "aarch64") {
            "windows-arm64"
        } else {
            "windows-x64"
        }
    } else if cfg!(target_os = "macos") {
        if cfg!(target_arch = "aarch64") {
            "macos-arm64"
        } else {
            "macos-x64"
        }
    } else if cfg!(target_arch = "aarch64") {
        "linux-arm64"
    } else {
        "linux-x64"
    };
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(dir) = std::env::var("KITSUNE_BLOOD_TOOLS") {
        candidates.push(PathBuf::from(dir));
    }
    candidates.push(workspace.join("resources").join("blood-tools").join(triple));
    candidates.push(workspace.join("target").join("blood-tools").join(triple));
    for ancestor in exe_ancestors() {
        candidates.push(ancestor.join("resources").join("blood-tools").join(triple));
    }
    candidates.into_iter().find(|p| p.is_dir())
}

fn exe_name(name: &str) -> String {
    if cfg!(target_os = "windows") {
        format!("{name}.exe")
    } else {
        name.to_string()
    }
}

fn resolve_tool(tools_dir: &Option<PathBuf>, name: &str) -> Option<PathBuf> {
    let file = exe_name(name);
    if let Some(dir) = tools_dir {
        let candidate = dir.join(&file);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    find_in_path(&file)
}

fn find_in_path(file: &str) -> Option<PathBuf> {
    type PathCache = HashMap<(String, OsString), Option<PathBuf>>;
    let path = std::env::var_os("PATH")?;
    static PATH_RESOLVED: OnceLock<Mutex<PathCache>> = OnceLock::new();
    let cache = PATH_RESOLVED.get_or_init(|| Mutex::new(HashMap::new()));
    let key = (file.to_string(), path.clone());
    if let Some(hit) = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(&key)
        .cloned()
    {
        return hit;
    }
    let found = std::env::split_paths(&path)
        .map(|dir| dir.join(file))
        .find(|candidate| candidate.is_file());
    if found.is_some() {
        cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(key, found.clone());
    }
    found
}

fn resolve_blood_bin(workspace: &Path) -> Option<PathBuf> {
    if let Ok(p) = std::env::var("KITSUNE_BLOOD_BIN") {
        let path = PathBuf::from(p);
        if path.is_file() {
            return Some(path);
        }
    }
    let file = exe_name("blood");
    // Buscar `.cache/blood-*/bin/blood` en el workspace y en los ancestros del ejecutable
    // (permite usar el compilador del repo al abrir otro workspace desde kitsune-gui).
    let ancestors = exe_ancestors();
    let mut roots: Vec<&Path> = Vec::with_capacity(1 + ancestors.len());
    roots.push(workspace);
    roots.extend(ancestors.iter().map(PathBuf::as_path));
    for root in roots {
        let cache = root.join(".cache");
        if let Ok(entries) = std::fs::read_dir(&cache) {
            let mut dirs: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
            dirs.sort();
            dirs.reverse();
            for dir in dirs {
                let candidate = dir.join("bin").join(&file);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
        for direct in [root.join(&file), root.join("blood").join(&file)] {
            if direct.is_file() {
                return Some(direct);
            }
        }
    }
    find_in_path(&file)
}

fn walk_files(root: &Path, out: &mut Vec<PathBuf>, max_files: usize) {
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        if out.len() >= max_files || depth > 14 {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut children: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        children.sort();
        children.reverse();
        for path in children {
            if out.len() >= max_files {
                break;
            }
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default();
            if meta.is_dir() {
                if matches!(
                    name.as_str(),
                    ".git"
                        | "target"
                        | "node_modules"
                        | ".cache"
                        | "dist"
                        | "build"
                        | ".next"
                        | "__pycache__"
                        | ".venv"
                        | "venv"
                ) {
                    continue;
                }
                stack.push((path, depth + 1));
            } else if meta.is_file() {
                out.push(path);
            }
        }
    }
}

fn is_binary_ext(ext: &str) -> bool {
    matches!(
        ext,
        "exe"
            | "dll"
            | "pdb"
            | "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "webp"
            | "ico"
            | "pdf"
            | "zip"
            | "gz"
            | "7z"
            | "rar"
            | "rlib"
            | "rmeta"
            | "o"
            | "a"
            | "lib"
            | "so"
            | "dylib"
            | "wasm"
            | "mp3"
            | "mp4"
            | "woff"
            | "woff2"
            | "ttf"
            | "otf"
            | "bin"
            | "db"
            | "sqlite"
    )
}

/// Búsqueda síncrona rápida de archivos (bfd con fallback Rust) para el menú `@`
/// del composer. Pensada para ejecutarse en un hilo de fondo.
pub fn quick_find_files(workspace: &Path, query: &str, limit: usize) -> Vec<String> {
    let runner = Runner::new(workspace.to_path_buf(), std::env::temp_dir());
    let limit = limit.clamp(1, 60);
    let query = query.trim();
    let mut results: Vec<String> = Vec::new();
    if let Some(bin) = &runner.bfd {
        let glob = if query.is_empty() {
            "*".to_string()
        } else if query.contains('*') || query.contains('?') {
            query.to_string()
        } else {
            format!("*{query}*")
        };
        let mut cmd = std::process::Command::new(bin);
        cmd.arg("--format")
            .arg("{}")
            .arg("-t")
            .arg("f")
            .arg("--max-results")
            .arg((limit * 3).to_string());
        if glob != "*" {
            cmd.arg("-g").arg(&glob);
        }
        cmd.arg(".");
        cmd.current_dir(&runner.workspace);
        cmd.stdin(Stdio::null());
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::null());
        sanitize_std_command_env(&mut cmd);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }
        if let Ok(out) = cmd.output()
            && out.status.success()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            for line in text.lines() {
                let rel = line
                    .trim()
                    .trim_start_matches("./")
                    .trim_start_matches(".\\")
                    .replace('\\', "/");
                if rel.is_empty() || rel.starts_with('(') || rel.starts_with('…') {
                    continue;
                }
                if !results.contains(&rel) {
                    results.push(rel);
                }
                if results.len() >= limit {
                    break;
                }
            }
        }
    }
    if results.is_empty() {
        let mut files = Vec::new();
        let root = runner.root_canon.clone();
        if root.is_dir() {
            walk_files(&root, &mut files, 8_000);
        }
        let needle = query.to_ascii_lowercase();
        let mut matches: Vec<String> = files
            .iter()
            .map(|p| runner.relative_display(p))
            .filter(|rel| {
                !rel.starts_with("target/")
                    && !rel.starts_with(".git/")
                    && (needle.is_empty() || rel.to_ascii_lowercase().contains(&needle))
            })
            .collect();
        matches.sort();
        matches.truncate(limit);
        results = matches;
    }
    results
}

/// Compila un patrón glob (`*.rs`, `src/**/*.rs`, `**/tests/*.blood`) a regex.
/// Un patrón con `/` se ancla a la raíz del workspace; sin `/` coincide con el
/// nombre base en cualquier profundidad.
fn compile_glob(pattern: &str) -> Option<regex::Regex> {
    let pattern = pattern.replace('\\', "/");
    let pattern = pattern.trim();
    if pattern.is_empty() {
        return None;
    }
    let anchored_at_root = pattern.contains('/') && !pattern.starts_with("**/");
    let mut regex = String::new();
    if anchored_at_root {
        regex.push('^');
    } else {
        regex.push_str("(?:^|/)");
    }
    let mut chars = pattern.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '*' => {
                if chars.peek() == Some(&'*') {
                    chars.next();
                    if chars.peek() == Some(&'/') {
                        chars.next();
                        regex.push_str("(?:.*/)?");
                    } else {
                        regex.push_str(".*");
                    }
                } else {
                    regex.push_str("[^/]*");
                }
            }
            '?' => regex.push_str("[^/]"),
            '.' | '+' | '(' | ')' | '|' | '^' | '$' | '[' | ']' | '{' | '}' | '\\' => {
                regex.push('\\');
                regex.push(ch);
            }
            other => regex.push(other),
        }
    }
    regex.push('$');
    RegexBuilder::new(&regex)
        .case_insensitive(cfg!(target_os = "windows"))
        .build()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::events::AgentEvent;
    use serde_json::json;
    use tokio::io::AsyncWriteExt;

    fn runner_for(tag: &str) -> (Runner, PathBuf) {
        let dir = std::env::temp_dir().join(format!("kitsune-runner-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(dir.join("src"));
        let runner = Runner::new(dir.clone(), dir.join("state"));
        (runner, dir)
    }

    #[test]
    fn resolve_path_jail_workspace() {
        let (runner, dir) = runner_for("jail");
        let inside = runner.resolve_path("src/nuevo.rs").expect("ruta interna");
        assert!(inside.starts_with(&runner.root_canon));
        assert!(inside.ends_with("nuevo.rs"));
        assert!(runner.resolve_path("../fuera.txt").is_err());
        assert!(runner.resolve_path("src/../../fuera.txt").is_err());
        let outside = dir.parent().unwrap().join("kitsune-fuera.txt");
        assert!(
            runner
                .resolve_path(outside.to_string_lossy().as_ref())
                .is_err()
        );
        assert!(runner.resolve_path("").is_err());
        assert!(runner.resolve_path("src/a..b.rs").is_ok());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn resolve_path_rechaza_symlinks_que_escapan() {
        let (runner, dir) = runner_for("symlink");
        let outside_dir =
            std::env::temp_dir().join(format!("kitsune-outside-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&outside_dir);
        let target = outside_dir.join("secreto.txt");
        let _ = std::fs::write(&target, "secreto");
        let link = dir.join("link.txt");
        #[cfg(unix)]
        let created = std::os::unix::fs::symlink(&target, &link).is_ok();
        #[cfg(windows)]
        let created = std::os::windows::fs::symlink_file(&target, &link).is_ok();
        if created {
            assert!(
                runner.resolve_path("link.txt").is_err(),
                "symlink fuera del workspace debe rechazarse"
            );
            let dangling = dir.join("dangling.txt");
            let missing = outside_dir.join("no-existe.txt");
            #[cfg(unix)]
            let dangling_created = std::os::unix::fs::symlink(&missing, &dangling).is_ok();
            #[cfg(windows)]
            let dangling_created = std::os::windows::fs::symlink_file(&missing, &dangling).is_ok();
            if dangling_created {
                assert!(runner.resolve_path("dangling.txt").is_err());
            }
        }
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(outside_dir);
    }

    #[test]
    fn read_file_rangos_y_archivo_vacio() {
        let (runner, dir) = runner_for("read");
        std::fs::write(dir.join("vacio.txt"), "").unwrap();
        let empty = runner
            .run_read_file(&json!({"path": "vacio.txt"}))
            .expect("archivo vacío");
        assert!(empty.text.contains("vacío"));
        assert!(!empty.is_error);

        std::fs::write(dir.join("lineas.txt"), "uno\ndos\ntres\ncuatro\n").unwrap();
        let out = runner
            .run_read_file(&json!({"path": "lineas.txt", "start_line": 2, "end_line": 3}))
            .expect("rango válido");
        assert!(out.text.contains("dos"));
        assert!(out.text.contains("tres"));
        assert!(!out.text.contains("uno"));
        assert!(!out.text.contains("cuatro"));
        assert!(
            runner
                .run_read_file(&json!({"path": "lineas.txt", "start_line": 3, "end_line": 2}))
                .is_err()
        );
        assert!(
            runner
                .run_read_file(&json!({"path": "lineas.txt", "start_line": 99}))
                .is_err()
        );
        let huge = runner.run_read_file(&json!({
            "path": "lineas.txt",
            "start_line": 18446744073709551615u64
        }));
        assert!(huge.is_err(), "start_line enorme no debe desbordar");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn edit_file_rechaza_utf8_invalido_vacio_y_rutas_protegidas() {
        let (runner, dir) = runner_for("edit");
        std::fs::write(dir.join("bin.txt"), [0xff, 0xfe, b'a']).unwrap();
        let err = runner
            .run_edit_file(&json!({"path": "bin.txt", "old_string": "a", "new_string": "b"}))
            .expect_err("UTF-8 inválido debe rechazarse");
        assert!(err.contains("UTF-8"));
        assert_eq!(
            std::fs::read(dir.join("bin.txt")).unwrap(),
            vec![0xff, 0xfe, b'a'],
            "el archivo original no debe corromperse"
        );

        std::fs::write(dir.join("ok.txt"), "hola mundo").unwrap();
        assert!(
            runner
                .run_edit_file(&json!({"path": "ok.txt", "old_string": "", "new_string": "x"}))
                .is_err()
        );
        assert!(
            runner
                .run_edit_file(
                    &json!({"path": ".git/config", "old_string": "a", "new_string": "b"})
                )
                .is_err()
        );
        assert!(
            runner
                .run_edit_file(&json!({
                    "path": ".kitsune/permissions-audit-log.txt",
                    "old_string": "a",
                    "new_string": "b"
                }))
                .is_err()
        );
        let ok = runner
            .run_edit_file(
                &json!({"path": "ok.txt", "old_string": "mundo", "new_string": "kitsune"}),
            )
            .expect("edición válida");
        assert!(ok.text.contains("edit_file OK"));
        assert_eq!(
            std::fs::read_to_string(dir.join("ok.txt")).unwrap(),
            "hola kitsune"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn create_project_sanea_slug_crea_carpeta_y_readme() {
        let (runner, dir) = runner_for("create-project");
        let panaderia = runner
            .run_create_project(&json!({"name": "Panadería Web"}))
            .expect("proyecto raíz");
        assert!(panaderia.text.contains("create_project OK: panaderia-web/"));
        assert!(panaderia.text.contains("panaderia-web/index.html"));
        assert!(dir.join("panaderia-web").is_dir());
        assert!(!panaderia.is_error);
        assert!(panaderia.diff.is_none());
        assert!(!dir.join("panaderia-web").join("README.md").exists());

        let nested = runner
            .run_create_project(&json!({"name": "Mi Proyecto", "parent": "proyectos"}))
            .expect("proyecto anidado");
        assert!(nested.text.contains("proyectos/mi-proyecto/"));
        assert!(dir.join("proyectos").join("mi-proyecto").is_dir());

        let with_readme = runner
            .run_create_project(&json!({
                "name": "Blog Personal",
                "parent": "proyectos",
                "description": "Un blog estático"
            }))
            .expect("proyecto con README");
        assert!(with_readme.text.contains("README.md"));
        assert_eq!(
            std::fs::read_to_string(
                dir.join("proyectos")
                    .join("blog-personal")
                    .join("README.md")
            )
            .expect("README.md"),
            "# Blog Personal\n\nUn blog estático\n"
        );

        let existing = runner
            .run_create_project(&json!({"name": "Panadería Web"}))
            .expect("idempotente");
        assert!(existing.text.contains("ya existe"));
        assert!(!existing.is_error);

        std::fs::write(dir.join("ocupado"), "archivo").unwrap();
        assert!(
            runner
                .run_create_project(&json!({"name": "ocupado"}))
                .is_err()
        );

        for bad in [
            json!({}),
            json!({"name": ""}),
            json!({"name": "   "}),
            json!({"name": "!!!"}),
            json!({"name": ".git"}),
            json!({"name": ".kitsune"}),
            json!({"name": "app", "parent": "../kitsune-escape-create-project"}),
            json!({"name": "app", "parent": "proyectos/../escape"}),
            json!({"name": "app", "parent": "/absoluto"}),
            json!({"name": "app", "parent": "C:\\absoluto"}),
            json!({"name": "app", "parent": ".git"}),
            json!({"name": "app", "parent": ".kitsune/sub"}),
            json!({"name": "app", "parent": "proyectos//sub"}),
        ] {
            assert!(
                runner.run_create_project(&bad).is_err(),
                "debe rechazar {bad}"
            );
        }
        assert!(
            !dir.parent()
                .map(|p| p.join("kitsune-escape-create-project").exists())
                .unwrap_or(false)
        );
        assert_eq!(
            runner.describe_command("create_project", &json!({"name": "Panadería Web"})),
            "create_project Panadería Web"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn glob_compilado_ancla_rutas_correctamente() {
        let rs = compile_glob("*.rs").unwrap();
        assert!(rs.is_match("src/main.rs"));
        assert!(rs.is_match("main.rs"));
        assert!(!rs.is_match("src/main.rs.bak"));
        let nested = compile_glob("src/**/*.rs").unwrap();
        assert!(nested.is_match("src/a.rs"));
        assert!(nested.is_match("src/deep/a.rs"));
        assert!(!nested.is_match("other/src/a.rs"));
        let prefix = compile_glob("**/tests/*.blood").unwrap();
        assert!(prefix.is_match("tests/a.blood"));
        assert!(prefix.is_match("crates/x/tests/a.blood"));
        assert!(!prefix.is_match("tests/sub/a.blood"));
    }

    #[test]
    fn skill_memory_y_propose_learning_funcionan() {
        let (runner, dir) = runner_for("aprender");
        let empty = runner
            .run_skill(&json!({"action": "list"}))
            .expect("skill list");
        assert!(
            empty.text.contains("No hay skills definidas"),
            "{}",
            empty.text
        );
        assert!(runner.run_skill(&json!({"action": "load"})).is_err());
        assert!(
            runner
                .run_skill(&json!({"action": "load", "name": "no-existe"}))
                .is_err()
        );
        assert!(runner.run_skill(&json!({"action": "otra"})).is_err());

        let empty_mem = runner
            .run_memory(&json!({"action": "list"}))
            .expect("memory list");
        assert!(empty_mem.text.contains("Sin recuerdos guardados"));
        let added = runner
            .run_memory(&json!({
                "action": "add",
                "text": "Preferencia durable: usar tabs en Rust."
            }))
            .expect("memory add");
        assert!(added.text.contains("Recuerdo guardado"), "{}", added.text);
        assert!(added.text.contains("proyecto"));
        let listed = runner
            .run_memory(&json!({"action": "list"}))
            .expect("memory list 2");
        assert!(listed.text.contains("usar tabs en Rust"));
        let found = runner
            .run_memory(&json!({"action": "search", "query": "tabs"}))
            .expect("memory search");
        assert!(found.text.contains("usar tabs en Rust"));
        assert!(runner.run_memory(&json!({"action": "search"})).is_err());
        assert!(runner.run_memory(&json!({"action": "add"})).is_err());
        let id = listed
            .text
            .split("(id: ")
            .nth(1)
            .and_then(|rest| rest.split(')').next())
            .unwrap_or("")
            .to_string();
        assert!(!id.is_empty(), "lista sin id: {}", listed.text);
        let forgotten = runner
            .run_memory(&json!({"action": "forget", "id": id}))
            .expect("memory forget");
        assert!(forgotten.text.contains("Recuerdo olvidado"));
        assert!(
            runner
                .run_memory(&json!({"action": "forget", "id": id}))
                .is_err()
        );

        let proposed = runner
            .run_propose_learning(&json!({
                "kind": "skill",
                "name": "revisar-diffs",
                "description": "Revisar diffs antes de cerrar",
                "when_to_use": "Al cerrar cambios",
                "body": "# Revisar\nPaso a paso."
            }))
            .expect("propose_learning");
        assert!(
            proposed.text.contains("Propuesta de skill 'revisar-diffs'"),
            "{}",
            proposed.text
        );
        assert!(crate::proposals::count_pending(&runner.state_dir) >= 1);
        assert!(
            runner
                .run_propose_learning(&json!({"kind": "otro", "name": "x", "description": "y"}))
                .is_err()
        );
        assert!(
            runner
                .run_propose_learning(&json!({
                    "kind": "memory",
                    "name": "preferencia-tabs",
                    "description": "Usar tabs para indentar en Rust"
                }))
                .is_ok()
        );

        assert_eq!(
            runner.describe_command("skill", &json!({"action": "load", "name": "revision"})),
            "skill load revision"
        );
        assert_eq!(
            runner.describe_command("skill", &json!({"action": "list"})),
            "skill list"
        );
        assert_eq!(
            runner.describe_command("memory", &json!({"action": "add", "scope": "global"})),
            "memory add global"
        );
        assert_eq!(
            runner.describe_command("memory", &json!({"action": "list"})),
            "memory list"
        );
        assert_eq!(
            runner.describe_command(
                "propose_learning",
                &json!({"kind": "skill", "name": "revisar-diffs"})
            ),
            "propose_learning skill revisar-diffs"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn read_stream_preserva_utf8_entre_chunks() {
        let (mut writer, reader) = tokio::io::duplex(64);
        let (tx, rx) = async_channel::bounded(8);
        let emitter = OutputEmitter::new(tx, "c1");
        let task = tokio::spawn(read_stream(
            Some(reader),
            OutputStream::Stdout,
            Some(emitter),
        ));
        let bytes = "holé\r\n".as_bytes();
        let split = bytes.iter().position(|b| *b == 0xC3).unwrap() + 1;
        writer.write_all(&bytes[..split]).await.unwrap();
        writer.write_all(&bytes[split..]).await.unwrap();
        drop(writer);
        let (collected, _truncado) = task.await.unwrap();
        assert_eq!(collected, "holé\r\n");
        assert!(
            !_truncado,
            "la entrada pequeña no debe marcarse como truncada"
        );
        let mut emitted = String::new();
        while let Ok(event) = rx.try_recv() {
            if let AgentEvent::ToolOutput { delta, .. } = event {
                emitted.push_str(&delta);
            }
        }
        assert_eq!(emitted, "holé\r\n");
    }

    #[test]
    fn normalize_shell_command_windows_transformaciones_bash() {
        let chain = normalize_shell_command_for(
            r#"mkdir -p "C:\tmp\Nueva carpeta" && cd "C:\tmp\Nueva carpeta""#,
            true,
        );
        assert!(
            chain.contains(r#"New-Item -ItemType Directory -Force -Path "C:\tmp\Nueva carpeta""#),
            "{chain}"
        );
        assert!(
            chain.contains(
                r#"; $__kitsune_ok = $?; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }; if (-not $__kitsune_ok) { exit 1 }; cd "C:\tmp\Nueva carpeta""#
            ),
            "{chain}"
        );
        assert!(!chain.contains("mkdir -p"), "{chain}");
        assert!(!chain.contains("&&"), "{chain}");

        let prefix = "$ErrorActionPreference = 'Continue'; $global:LASTEXITCODE = 0; ";
        let suffix = "; $__kitsune_ok = $?; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }; if (-not $__kitsune_ok) { exit 1 }";
        assert!(chain.starts_with(prefix), "{chain}");
        assert!(chain.ends_with(suffix), "{chain}");

        let mkdir = normalize_shell_command_for(r#"mkdir "C:\tmp\x""#, true);
        assert!(
            mkdir.contains(r#"New-Item -ItemType Directory -Force -Path "C:\tmp\x""#),
            "{mkdir}"
        );
        assert!(mkdir.ends_with(suffix), "{mkdir}");
        assert!(!mkdir.contains("mkdir"), "{mkdir}");

        let mkdir_flags = normalize_shell_command_for("MKDIR -pv sub/dir", true);
        assert!(
            mkdir_flags.contains("New-Item -ItemType Directory -Force -Path sub/dir"),
            "{mkdir_flags}"
        );
        assert!(mkdir_flags.ends_with(suffix), "{mkdir_flags}");

        let rm = normalize_shell_command_for("rm -rf target", true);
        assert!(
            rm.contains("Remove-Item -Recurse -Force -ErrorAction SilentlyContinue -Path target"),
            "{rm}"
        );
        let rm_f = normalize_shell_command_for("rm -f target/a.txt", true);
        assert!(
            rm_f.contains("Remove-Item -Force -ErrorAction SilentlyContinue -Path target/a.txt"),
            "{rm_f}"
        );
        assert!(!rm_f.contains("-Recurse"), "{rm_f}");
        let rm_rf_sep = normalize_shell_command_for("rm -r -f target", true);
        assert!(
            rm_rf_sep
                .contains("Remove-Item -Recurse -Force -ErrorAction SilentlyContinue -Path target"),
            "{rm_rf_sep}"
        );
        for wrapped in [&mkdir, &mkdir_flags, &rm, &rm_f, &rm_rf_sep] {
            assert!(wrapped.starts_with(prefix), "{wrapped}");
            assert!(wrapped.ends_with(suffix), "{wrapped}");
        }
        let rm_r = normalize_shell_command_for("rm -r carpeta", true);
        assert!(
            rm_r.contains("Remove-Item -Recurse -ErrorAction SilentlyContinue -Path carpeta"),
            "{rm_r}"
        );
        let rm_rare = normalize_shell_command_for("rm --recursive target", true);
        assert!(rm_rare.contains("rm --recursive target"), "{rm_rare}");
        assert!(!rm_rare.contains("Remove-Item"), "{rm_rare}");

        let touch = normalize_shell_command_for(r#"touch "a b.txt""#, true);
        assert!(
            touch.contains(r#"New-Item -ItemType File -Force -Path "a b.txt""#),
            "{touch}"
        );

        let export = normalize_shell_command_for("export FOO=bar", true);
        assert!(export.contains("$env:FOO = 'bar'"), "{export}");
        let quoted = normalize_shell_command_for("export MSG=\"a'b\"", true);
        assert!(quoted.contains("$env:MSG = 'a''b'"), "{quoted}");

        // Un comando de un solo segmento sin transformar también se envuelve
        // para detectar errores de cmdlets de PowerShell.
        let echo = normalize_shell_command_for(r#"echo "a && b""#, true);
        assert!(echo.starts_with(prefix), "{echo}");
        assert!(echo.ends_with(suffix), "{echo}");
        assert!(echo.contains(r#"echo "a && b""#), "{echo}");

        let quoted_cmd = normalize_shell_command_for(r#"Write-Output 'mkdir -p x'"#, true);
        assert!(quoted_cmd.starts_with(prefix), "{quoted_cmd}");
        assert!(quoted_cmd.ends_with(suffix), "{quoted_cmd}");
        assert!(
            quoted_cmd.contains(r#"Write-Output 'mkdir -p x'"#),
            "{quoted_cmd}"
        );
        assert!(!quoted_cmd.contains("New-Item"), "{quoted_cmd}");

        let cargo = normalize_shell_command_for("cargo check --workspace", true);
        assert_eq!(
            cargo,
            format!("{prefix}cargo check --workspace{suffix}"),
            "{cargo}"
        );

        // Fuera de Windows no se transforma nada.
        assert_eq!(
            normalize_shell_command_for("mkdir -p x && rm -rf y", false),
            "mkdir -p x && rm -rf y"
        );
    }

    #[tokio::test]
    async fn exec_shell_normaliza_mkdir_idempotente() {
        let (runner, dir) = runner_for("shell-norm");
        let cancel: CancelFlag = Arc::new(AtomicBool::new(false));
        let exec = runner
            .execute(
                "sess",
                "c1",
                "exec_shell",
                &json!({
                    "command": "mkdir -p \"sub dir\" && mkdir -p \"sub dir\"",
                    "timeout_ms": 30000
                }),
                &cancel,
                None,
            )
            .await;
        assert!(!exec.is_error, "salida: {}", exec.compressed.text);
        assert!(dir.join("sub dir").is_dir());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn web_fetch_bloquea_direcciones_locales_y_esquemas_invalidos() {
        let (runner, dir) = runner_for("web-ssrf");
        let cancel: CancelFlag = Arc::new(AtomicBool::new(false));
        for url in [
            "http://127.0.0.1:9/",
            "http://localhost:8080/admin",
            "http://169.254.169.254/latest/meta-data/",
            "file:///C:/Windows/win.ini",
        ] {
            let exec = runner
                .execute(
                    "sess",
                    "c_web_block",
                    "web_fetch",
                    &json!({ "url": url }),
                    &cancel,
                    None,
                )
                .await;
            assert!(
                exec.is_error,
                "web_fetch debe bloquear {url}: {}",
                exec.compressed.text
            );
            assert!(
                exec.compressed.text.contains("bloquead")
                    || exec.compressed.text.contains("solo se permite"),
                "mensaje claro para {url}: {}",
                exec.compressed.text
            );
        }
        let missing = runner
            .execute(
                "sess",
                "c_web_missing",
                "web_fetch",
                &json!({}),
                &cancel,
                None,
            )
            .await;
        assert!(missing.is_error);
        assert!(missing.compressed.text.contains("falta 'url'"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn web_search_rechaza_query_vacia() {
        let (runner, dir) = runner_for("web-query-vacia");
        let cancel: CancelFlag = Arc::new(AtomicBool::new(false));
        let exec = runner
            .execute(
                "sess",
                "c_web_empty",
                "web_search",
                &json!({ "query": "   " }),
                &cancel,
                None,
            )
            .await;
        assert!(exec.is_error);
        assert!(
            exec.compressed.text.contains("falta 'query'"),
            "{}",
            exec.compressed.text
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn exec_shell_cmdlet_fallido_devuelve_is_error() {
        let (runner, dir) = runner_for("shell-cmdlet-fail");
        let cancel: CancelFlag = Arc::new(AtomicBool::new(false));
        let exec = runner
            .execute(
                "sess",
                "c_fail",
                "exec_shell",
                &json!({
                    "command": "Get-Item \"C:\\ruta_inexistente_kitsune_xyz\"",
                    "timeout_ms": 30000
                }),
                &cancel,
                None,
            )
            .await;
        assert!(
            exec.is_error,
            "un cmdlet que falla debe devolver is_error=true: {}",
            exec.compressed.text
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn exec_shell_comando_exitoso_devuelve_ok() {
        let (runner, dir) = runner_for("shell-cmdlet-ok");
        let cancel: CancelFlag = Arc::new(AtomicBool::new(false));
        let exec = runner
            .execute(
                "sess",
                "c_ok",
                "exec_shell",
                &json!({
                    "command": "Write-Output ok",
                    "timeout_ms": 30000
                }),
                &cancel,
                None,
            )
            .await;
        assert!(
            !exec.is_error,
            "Write-Output ok debe devolver is_error=false: {}",
            exec.compressed.text
        );
        assert!(
            exec.compressed.text.contains("ok"),
            "salida inesperada: {}",
            exec.compressed.text
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn entorno_de_comandos_usa_allowlist_estricta() {
        let secretos = [
            ("GH_TOKEN", "ghp_secreto"),
            ("GITHUB_TOKEN", "ghp_secreto"),
            ("NPM_TOKEN", "npm_secreto"),
            ("HF_TOKEN", "hf_secreto"),
            ("AWS_SESSION_TOKEN", "aws_sesion"),
            ("AWS_ACCESS_KEY_ID", "AKIAEJEMPLO"),
            ("AWS_SECRET_ACCESS_KEY", "aws_secreto"),
            ("GOOGLE_APPLICATION_CREDENTIALS", r"C:\creds.json"),
            ("OPENAI_API_KEY", "sk-secreta"),
            ("NY_API_KEY", "ny-secreta"),
            ("CUSTOM_SECRET", "secreto"),
            ("DATABASE_URL", "postgres://usuario:clave@host/db"),
            ("KITSUNE_BLOOD_BIN", r"C:\blood.exe"),
            ("KITSUNE_BLOOD_TOOLS", r"C:\tools"),
            ("KITSUNE_API_URL", "http://localhost"),
            ("SOME_PASSWORD", "clave"),
            ("AUTH_COOKIE", "cookie"),
            ("RANDOM_VAR", "no-pasa"),
        ];
        let permitidas = [
            ("PATH", r"C:\Windows\System32;/usr/bin"),
            ("PATHEXT", ".COM;.EXE;.BAT"),
            ("SYSTEMROOT", r"C:\Windows"),
            ("WINDIR", r"C:\Windows"),
            ("COMSPEC", r"C:\Windows\System32\cmd.exe"),
            ("TEMP", r"C:\Temp"),
            ("TMP", r"C:\Temp"),
            ("USERPROFILE", r"C:\Users\prueba"),
            ("APPDATA", r"C:\Users\prueba\AppData\Roaming"),
            ("LOCALAPPDATA", r"C:\Users\prueba\AppData\Local"),
            ("HOMEDRIVE", "C:"),
            ("HOMEPATH", r"\Users\prueba"),
            ("PROGRAMFILES", r"C:\Program Files"),
            ("PROGRAMFILES(X86)", r"C:\Program Files (x86)"),
            ("PROGRAMDATA", r"C:\ProgramData"),
            ("CARGO_HOME", r"C:\Users\prueba\.cargo"),
            ("RUSTUP_HOME", r"C:\Users\prueba\.rustup"),
            ("RUSTUP_TOOLCHAIN", "stable-x86_64-pc-windows-msvc"),
            ("CARGO_TARGET_DIR", r"C:\tmp\target"),
            ("RUST_BACKTRACE", "1"),
            ("HOME", "/home/prueba"),
            ("USER", "prueba"),
            ("LOGNAME", "prueba"),
            ("LANG", "es_ES.UTF-8"),
            ("LC_ALL", "es_ES.UTF-8"),
            ("SHELL", "/bin/bash"),
            ("TERM", "xterm-256color"),
            ("TMPDIR", "/tmp"),
        ];
        let mut entrada: Vec<(String, String)> = Vec::new();
        for (k, v) in permitidas {
            entrada.push((k.to_string(), v.to_string()));
        }
        for (k, v) in secretos {
            entrada.push((k.to_string(), v.to_string()));
        }
        let salida = sanitized_command_env_pairs(entrada);
        let has = |key: &str| {
            salida
                .iter()
                .any(|(existing, _)| existing.eq_ignore_ascii_case(key))
        };
        for (clave, _) in secretos {
            assert!(!has(clave), "{clave} no debe llegar al proceso hijo");
        }
        for (clave, valor) in permitidas {
            let par = salida
                .iter()
                .find(|(existing, _)| existing == clave)
                .unwrap_or_else(|| panic!("falta variable permitida {clave}"));
            assert_eq!(par.1, valor, "valor alterado para {clave}");
        }
        assert_eq!(
            salida.len(),
            permitidas.len(),
            "solo debe pasar la allowlist"
        );

        // En Windows los nombres pueden venir con otra capitalización; se
        // conserva el nombre original y el valor.
        let capitalizadas = sanitized_command_env_pairs(vec![
            ("Path".to_string(), r"C:\Windows".to_string()),
            ("systemroot".to_string(), r"C:\Windows".to_string()),
            ("gh_token".to_string(), "no".to_string()),
        ]);
        assert_eq!(
            capitalizadas,
            vec![
                ("Path".to_string(), r"C:\Windows".to_string()),
                ("systemroot".to_string(), r"C:\Windows".to_string()),
            ]
        );
    }

    #[test]
    fn powershell_script_antepone_utf8_sin_duplicar_erroraction() {
        let normalized = normalize_shell_command_for("Write-Output hola", true);
        let script = powershell_script(&normalized);
        assert_eq!(
            script.matches("$ErrorActionPreference").count(),
            1,
            "no debe duplicar $ErrorActionPreference: {script}"
        );
        assert!(
            script.contains("[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)"),
            "{script}"
        );
        assert!(
            script.contains("$OutputEncoding = [Console]::OutputEncoding"),
            "{script}"
        );
        assert!(script.contains("Write-Output hola"), "{script}");
        assert!(
            script.ends_with(
                "; $__kitsune_ok = $?; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }; if (-not $__kitsune_ok) { exit 1 }"
            ),
            "{script}"
        );
        assert!(
            script.contains("$ErrorActionPreference = 'Continue'"),
            "debe usar Continue para no abortar con stderr nativo redirigido: {script}"
        );
        // Si el comando ya trae su propio $ErrorActionPreference no se añade otro.
        let custom = powershell_script("$ErrorActionPreference='Stop'; echo ok");
        assert_eq!(
            custom.matches("$ErrorActionPreference").count(),
            1,
            "{custom}"
        );
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn exec_shell_background_devuelve_pid_y_logs() {
        let (runner, dir) = runner_for("shell-bg-ok");
        let cancel: CancelFlag = Arc::new(AtomicBool::new(false));
        let exec = runner
            .execute(
                "sess",
                "c_bg_ok",
                "exec_shell",
                &json!({
                    "command": "Write-Output hola_background; Start-Sleep -Seconds 5",
                    "background": true
                }),
                &cancel,
                None,
            )
            .await;
        assert!(
            !exec.is_error,
            "el proceso en segundo plano debe quedar vivo: {}",
            exec.compressed.text
        );
        assert!(
            exec.compressed.text.contains("PID"),
            "{}",
            exec.compressed.text
        );
        assert!(
            exec.compressed.text.contains("Log stdout"),
            "{}",
            exec.compressed.text
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn exec_shell_background_muestra_error_si_muere_al_arrancar() {
        let (runner, dir) = runner_for("shell-bg-fail");
        let cancel: CancelFlag = Arc::new(AtomicBool::new(false));
        let exec = runner
            .execute(
                "sess",
                "c_bg_fail",
                "exec_shell",
                &json!({
                    "command": "cmd /c \"echo boom_background 1>&2 & exit /b 3\"",
                    "background": true
                }),
                &cancel,
                None,
            )
            .await;
        assert!(
            exec.is_error,
            "si el proceso muere al arrancar debe devolver error: {}",
            exec.compressed.text
        );
        assert!(
            exec.compressed.text.contains("terminó inmediatamente"),
            "{}",
            exec.compressed.text
        );
        assert!(
            exec.compressed.text.contains("boom_background"),
            "debe incluir la salida de error del proceso: {}",
            exec.compressed.text
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn exec_shell_stderr_nativo_redirigido_no_aborta_y_se_ve_el_error() {
        let (runner, dir) = runner_for("shell-native-stderr");
        let cancel: CancelFlag = Arc::new(AtomicBool::new(false));
        let exec = runner
            .execute(
                "sess",
                "c_stderr",
                "exec_shell",
                &json!({
                    "command": "cmd /c \"echo boom_nativo 1>&2 & exit /b 0\" 2>&1 | Out-File nativo.log; Get-Content nativo.log",
                    "timeout_ms": 30000
                }),
                &cancel,
                None,
            )
            .await;
        assert!(
            exec.compressed.text.contains("boom_nativo"),
            "el stderr nativo redirigido debe quedar visible: {}",
            exec.compressed.text
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn exec_shell_sigue_tras_fallo_de_nativo_y_propaga_codigo() {
        let (runner, dir) = runner_for("shell-native-continue");
        let cancel: CancelFlag = Arc::new(AtomicBool::new(false));
        let exec = runner
            .execute(
                "sess",
                "c_continue",
                "exec_shell",
                &json!({
                    "command": "cmd /c \"exit /b 7\" 2>$null; Write-Output DESPUES_DEL_FALLO",
                    "timeout_ms": 30000
                }),
                &cancel,
                None,
            )
            .await;
        assert!(
            exec.compressed.text.contains("DESPUES_DEL_FALLO"),
            "un nativo fallido no debe abortar el resto del script: {}",
            exec.compressed.text
        );
        assert!(
            exec.is_error,
            "el código de salida del nativo debe propagarse: {}",
            exec.compressed.text
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn clean_powershell_output_extrae_errores_clixml() {
        let raw = "salida normal\n#< CLIXML\n<Objs Version=\"1.0\"><S S=\"Error\">node : TypeError: http.create no es una funci&oacute;n_x000D__x000A_</S><S S=\"Warning\">aviso &lt;x&gt;</S><Obj S=\"progress\"></Obj></Objs>";
        let cleaned = clean_powershell_output(raw);
        assert!(cleaned.starts_with("salida normal"), "{cleaned}");
        assert!(
            cleaned.contains("node : TypeError: http.create"),
            "{cleaned}"
        );
        assert!(cleaned.contains("aviso <x>"), "{cleaned}");
        assert!(!cleaned.contains("CLIXML"), "{cleaned}");
        // Sin CLIXML el texto se conserva tal cual.
        assert_eq!(clean_powershell_output("hola\nmundo"), "hola\nmundo");
    }

    #[test]
    fn encoded_command_usa_utf16le_y_base64() {
        assert_eq!(encode_utf16le_base64(""), "");
        assert_eq!(encode_utf16le_base64("A"), "QQA=");
        assert_eq!(encode_utf16le_base64("abc"), "YQBiAGMA");
        assert_eq!(encode_utf16le_base64("ñ"), "8QA=");
        // Un script con acentos y multilínea codifica sin perder caracteres.
        let script = "Write-Output \"panadería\"\nWrite-Output 'ñ'";
        let encoded = encode_utf16le_base64(script);
        assert!(encoded.starts_with("VwByAGkAdABlAC0ATwB1AHQAcAB1AHQA"));
        assert!(!encoded.contains('\n'));
    }

    #[test]
    fn detecta_heredocs_bash_fuera_de_comillas_y_here_strings() {
        for cmd in [
            "cat <<EOF\nhola\nEOF",
            "cat <<'EOF' > out.txt",
            "diff <(ls) <<< \"x\"",
            "cat > file.txt <<- EOF",
            "ls && cat <<EOF",
            "Get-Content x\ncat <<EOF",
        ] {
            assert!(contains_bash_heredoc(cmd), "debe detectar heredoc: {cmd}");
        }
        for cmd in [
            r#"Write-Output "a << b""#,
            "Write-Output 'a << b'",
            "$x = @'\ncat <<EOF\n'@",
            "$x = @\"\ncat <<EOF\n\"@",
            "# ejemplo << en comentario\nWrite-Output ok",
            "<# bloque << comentado #>\nWrite-Output ok",
            "blood_grep '<<' src",
            "Get-ChildItem -Filter *.rs",
        ] {
            assert!(
                !contains_bash_heredoc(cmd),
                "no debe detectar heredoc: {cmd}"
            );
        }
    }

    #[test]
    fn detecta_operador_or_y_traduce_dev_null() {
        assert!(contains_unquoted("echo a || echo b", "||"));
        assert!(contains_unquoted("cargo check || true", "||"));
        assert!(!contains_unquoted("Write-Output 'a || b'", "||"));
        assert!(!contains_unquoted("Write-Output \"a || b\"", "||"));
        assert!(!contains_unquoted("# comentario ||\nWrite-Output ok", "||"));
        assert!(!contains_unquoted("$x = @'\na || b\n'@", "||"));

        let translated = normalize_shell_command_for("cargo test 2>/dev/null && echo ok", true);
        assert!(translated.contains("cargo test 2>$null"), "{translated}");
        assert!(!translated.contains("/dev/null"), "{translated}");
        let spaced = normalize_shell_command_for("cargo test 2> /dev/null", true);
        assert!(spaced.contains("2> $null"), "{spaced}");
        assert!(!spaced.contains("/dev/null"), "{spaced}");
        let amp = normalize_shell_command_for("cargo test &>/dev/null", true);
        assert!(amp.contains("&>$null"), "{amp}");
        let quoted = normalize_shell_command_for("Write-Output \"/dev/null\" 2>&1", true);
        assert!(quoted.contains("\"/dev/null\""), "{quoted}");
        assert!(quoted.contains("2>&1"), "{quoted}");
        // Fuera de Windows no se traduce nada.
        assert_eq!(
            normalize_shell_command_for("cargo test 2>/dev/null || true", false),
            "cargo test 2>/dev/null || true"
        );
        // La normalización preserva los acentos UTF-8 intactos.
        let acentos =
            normalize_shell_command_for("Write-Output \"panadería ¿qué? ñ\" && echo fin", true);
        assert!(acentos.contains("panadería ¿qué? ñ"), "{acentos}");
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn exec_shell_salida_utf8_conserva_acentos() {
        let (runner, dir) = runner_for("shell-utf8");
        let cancel: CancelFlag = Arc::new(AtomicBool::new(false));
        let exec = runner
            .execute(
                "sess",
                "c_utf8",
                "exec_shell",
                &json!({
                    "command": "Write-Output \"panadería ¿qué? ñ\"",
                    "timeout_ms": 30000
                }),
                &cancel,
                None,
            )
            .await;
        assert!(!exec.is_error, "salida: {}", exec.compressed.text);
        assert!(
            exec.compressed.text.contains("panadería ¿qué? ñ"),
            "los acentos deben conservarse: {:?}",
            exec.compressed.text
        );
        assert!(
            !exec.compressed.text.contains('\u{FFFD}'),
            "no debe haber caracteres de reemplazo: {:?}",
            exec.compressed.text
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn exec_shell_rechaza_heredoc_y_or_or_con_mensaje_claro() {
        let (runner, dir) = runner_for("shell-guards");
        let cancel: CancelFlag = Arc::new(AtomicBool::new(false));
        let heredoc = runner
            .execute(
                "sess",
                "c_heredoc",
                "exec_shell",
                &json!({
                    "command": "cat <<EOF\nhola\nEOF",
                    "timeout_ms": 30000
                }),
                &cancel,
                None,
            )
            .await;
        assert!(heredoc.is_error, "{}", heredoc.compressed.text);
        assert!(
            heredoc.compressed.text.contains("heredocs bash"),
            "{}",
            heredoc.compressed.text
        );
        let or_or = runner
            .execute(
                "sess",
                "c_oror",
                "exec_shell",
                &json!({
                    "command": "Write-Output a || Write-Output b",
                    "timeout_ms": 30000
                }),
                &cancel,
                None,
            )
            .await;
        assert!(or_or.is_error, "{}", or_or.compressed.text);
        assert!(
            or_or.compressed.text.contains("operador ||"),
            "{}",
            or_or.compressed.text
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Extrae el número que sigue a "PID " en un mensaje de salida.
    fn extraer_pid_de_texto(texto: &str) -> Option<u32> {
        let marca = "PID ";
        let start = texto.find(marca)?;
        let resto = &texto[start + marca.len()..];
        let end = resto
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(resto.len());
        resto[..end].parse::<u32>().ok()
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn exec_shell_salida_grande_avisa_truncado() {
        let (runner, dir) = runner_for("shell-trunc");
        let cancel: CancelFlag = Arc::new(AtomicBool::new(false));
        let exec = runner
            .execute(
                "sess",
                "c_trunc",
                "exec_shell",
                &json!({
                    "command": "1..15000 | ForEach-Object { 'línea-de-relleno-para-consumir-capacidad-numero-$_ con-texto-extra-para-llenar-rápido' }",
                    "timeout_ms": 60000
                }),
                &cancel,
                None,
            )
            .await;
        assert!(
            !exec.is_error,
            "el comando debe ejecutarse: {}",
            exec.compressed.text
        );
        assert!(
            exec.compressed
                .text
                .contains("[aviso: salida truncada a 512 KB"),
            "debe advertir del truncado silencioso: {}",
            exec.compressed.text
        );
        assert!(
            exec.compressed
                .text
                .contains("el crudo completo no está disponible"),
            "{}",
            exec.compressed.text
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn proceso_en_segundo_plano_listar_y_matar() {
        let (runner, dir) = runner_for("shell-bg-listkill");
        let cancel: CancelFlag = Arc::new(AtomicBool::new(false));
        let exec = runner
            .execute(
                "sess",
                "c_bg_list",
                "exec_shell",
                &json!({
                    "command": "Start-Sleep -Seconds 30",
                    "background": true
                }),
                &cancel,
                None,
            )
            .await;
        assert!(!exec.is_error, "debe iniciar: {}", exec.compressed.text);
        let pid = extraer_pid_de_texto(&exec.compressed.text)
            .expect("el mensaje de inicio debe contener el PID");

        // process_list: debe listarlo como vivo con comando y logs.
        let list = runner
            .execute("sess", "c_list", "process_list", &json!({}), &cancel, None)
            .await;
        assert!(!list.is_error, "{}", list.compressed.text);
        assert!(
            list.compressed.text.contains(&format!("PID {pid}")),
            "{}",
            list.compressed.text
        );
        assert!(
            list.compressed.text.contains("vivo"),
            "{}",
            list.compressed.text
        );
        assert!(
            list.compressed.text.contains("Log stdout"),
            "{}",
            list.compressed.text
        );

        // process_kill: mata el árbol y devuelve resultado claro.
        let kill = runner
            .execute(
                "sess",
                "c_kill",
                "process_kill",
                &json!({"pid": pid}),
                &cancel,
                None,
            )
            .await;
        assert!(!kill.is_error, "{}", kill.compressed.text);
        assert!(
            kill.compressed.text.contains("terminados correctamente"),
            "{}",
            kill.compressed.text
        );

        // Tras matar, process_list ya no debe listarlo.
        let list2 = runner
            .execute("sess", "c_list2", "process_list", &json!({}), &cancel, None)
            .await;
        assert!(!list2.is_error, "{}", list2.compressed.text);
        assert!(
            !list2.compressed.text.contains(&format!("PID {pid}")),
            "{}",
            list2.compressed.text
        );

        // process_kill a PID inexistente: error claro, sin panic.
        let kill2 = runner
            .execute(
                "sess",
                "c_kill2",
                "process_kill",
                &json!({"pid": 999999u32}),
                &cancel,
                None,
            )
            .await;
        assert!(kill2.is_error, "{}", kill2.compressed.text);
        assert!(
            kill2.compressed.text.contains("No se encontró"),
            "{}",
            kill2.compressed.text
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
