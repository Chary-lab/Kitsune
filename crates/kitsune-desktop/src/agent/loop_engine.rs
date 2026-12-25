//! Motor agéntico autónomo: bucle Prompt → Streaming → Tool Calls → Permisos →
//! Ejecución Blood → Compresión → Guard/Evidencia → Compactación → Respuesta final.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_channel::{Receiver, Sender};
use futures::future::join_all;
use serde_json::{Value, json};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::agent::client::{
    CancelFlag, ChatRequest, LlmClient, LlmError, SUMMARY_INSTRUCTION_MARKER, StreamEvent,
};
use crate::agent::context::{ContextManager, Message, Role, ToolCall};
use crate::agent::events::{
    AgentEvent, AgentMode, ApprovalDecision, ApprovalRequest, AutonomyMode, Command, OutputStream,
    ProviderCredential, QuestionOption, QuestionRequest, RiskLevel, StopReason, ToolStatus,
    UsageTelemetry,
};
use crate::agent::guard::{
    EvidenceLedger, GuardVerdict, LoopGuard, MAX_VERIFY_NUDGES, VerifyAction,
};
use crate::agent::models::{ModelSpec, TokenUsage};
use crate::agent::policy::{Effect, Policy};
use crate::agent::roles::SubagentRole;
use crate::blood::compressor::{compress_tool_output, estimate_tokens};
use crate::blood::registry;
use crate::blood::runner::{FileSnapshot, OutputEmitter, Runner, ToolExecution};

const DEFAULT_MAX_STEPS: u32 = 24;
const DEFAULT_MAX_TURN_COST: f64 = 1.50;
/// Pasos que se espera antes de reintentar la auto-compactación dentro del turno
/// cuando el último intento no redujo nada (el exceso está en el prefijo fijo).
const COMPACTION_BACKOFF_STEPS: u32 = 3;

const PLAN_MODE_PROMPT: &str = r#"# MODO PLAN (solo lectura de código)
Estás en Modo PLAN (solo lectura de código): no edites archivos ni ejecutes shell; entrega el plan en tu respuesta Markdown y delega investigación con spawn_subagent usando agent='explorer' (en PLAN los demás roles se fuerzan a explorador). Puedes investigar con blood_map, blood_grep, blood_find, blood_json y read_file.
Puedes usar `question` durante el PLAN para resolver dudas, ambigüedades o decisiones de diseño con el usuario antes de cerrar el plan (con 2-5 opciones claras cuando aplique).
Entrega el plan como respuesta: objetivo, archivos/símbolos afectados, pasos numerados, riesgos y verificación propuesta. No intentes modificar archivos."#;

/// Herramientas base que no se anuncian en Modo PLAN porque PolicyGate las
/// bloquea en ese modo (edición de código, shell y verificación/ejecución).
/// `memory` y `propose_learning` sí se conservan: en PLAN la memoria permite
/// `list`/`search` y `propose_learning` solo crea borradores aprobables.
/// Máximo de caracteres del reporte de un subagente que se reenvía al padre.
const SUBAGENT_REPORT_MAX_CHARS: usize = 4_000;
const PLAN_DISABLED_TOOLS: &[&str] = &[
    "edit_file",
    "write_file",
    "create_project",
    "exec_shell",
    "blood_verify",
    "blood_run",
];

/// Lista efectiva de herramientas deshabilitadas para una petición: ajustes del
/// usuario + herramientas mutantes/de ejecución bloqueadas en Modo PLAN. Se usa
/// tanto para filtrar el catálogo enviado como para estimar sus tokens.
fn effective_disabled_tools(agent_mode: AgentMode, user_disabled: &[String]) -> Vec<String> {
    let mut disabled = user_disabled.to_vec();
    if agent_mode.is_plan() {
        for tool in PLAN_DISABLED_TOOLS {
            if !disabled.iter().any(|existing| existing.as_str() == *tool) {
                disabled.push((*tool).to_string());
            }
        }
    }
    disabled
}

/// Ventana de contexto efectiva para el presupuesto interno del motor.
/// Un `0` significa "desconocida" (ni el proveedor ni la caché publicaron la
/// ventana): se usa 128k solo como presupuesto interno, nunca en la UI.
fn effective_context_window(win: u64) -> u64 {
    if win == 0 { 128_000 } else { win.max(16_000) }
}

/// Tipo de verificación apropiado para el proyecto del workspace.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VerifyKind {
    Rust,
    Blood,
    Node,
    Static,
    Generic,
}

/// Detecta el tipo de proyecto con comprobaciones de solo lectura y baratas
/// (archivos característicos + escaneo superficial de extensiones estáticas).
fn workspace_verify_kind(workspace: &Path) -> VerifyKind {
    if workspace.join("Cargo.toml").is_file() {
        return VerifyKind::Rust;
    }
    if workspace.join("package.blood").is_file()
        || workspace.join("blood").join("package.blood").is_file()
    {
        return VerifyKind::Blood;
    }
    if workspace.join("package.json").is_file() {
        return VerifyKind::Node;
    }
    if workspace_has_static_sources(workspace) {
        return VerifyKind::Static;
    }
    VerifyKind::Generic
}

fn workspace_has_static_sources(workspace: &Path) -> bool {
    const STATIC_EXTS: &[&str] = &["html", "htm", "css", "js", "ts", "md"];
    const MAX_ENTRIES: usize = 400;
    let mut dirs: Vec<PathBuf> = vec![workspace.to_path_buf()];
    for sub in [
        "css", "js", "src", "styles", "scripts", "assets", "public", "static",
    ] {
        let candidate = workspace.join(sub);
        if candidate.is_dir() {
            dirs.push(candidate);
        }
    }
    let mut inspected = 0usize;
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            inspected += 1;
            if inspected > MAX_ENTRIES {
                return false;
            }
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(ext) = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_ascii_lowercase())
            else {
                continue;
            };
            if STATIC_EXTS.contains(&ext.as_str()) {
                return true;
            }
        }
    }
    false
}

/// Instrucción concreta de verificación según el tipo de proyecto.
fn verification_hint(kind: VerifyKind) -> &'static str {
    match kind {
        VerifyKind::Rust => {
            "Ejecuta blood_verify (lang=auto/rust) o exec_shell con `cargo check`/`cargo test`/`cargo clippy`."
        }
        VerifyKind::Blood => {
            "Ejecuta blood_verify con lang=blood (o file=*.blood) o `blood check`/`blood test`."
        }
        VerifyKind::Node => {
            "Ejecuta exec_shell con `npm test`, `npm run build`, `npm run lint` o `node --check` sobre los JS modificados."
        }
        VerifyKind::Static => {
            "Valida los archivos modificados con exec_shell (p. ej. `node --check` para JS, o comprobar que existen y que el HTML/CSS está bien formado con Test-Path/Select-String/Get-Content); no uses blood_verify ni cargo en un proyecto estático."
        }
        VerifyKind::Generic => {
            "Valida los archivos modificados con exec_shell (comprobación de sintaxis, tests o existencia/estructura de los archivos) o las herramientas de verificación del proyecto."
        }
    }
}

/// Divide un comando de shell/PowerShell en segmentos de nivel superior
/// (saltos de línea, `;`, `&&`, `||`), respetando comillas simples/dobles,
/// escapes con backtick y here-strings de PowerShell (`@'...'@`, `@"..."@`).
/// Los comentarios `#` al inicio de un segmento se ignoran.
fn split_shell_segments(cmd: &str) -> Vec<String> {
    let chars: Vec<char> = cmd.chars().collect();
    let mut segments: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0usize;

    let push_segment = |segments: &mut Vec<String>, current: &mut String| {
        let trimmed = current.trim();
        if !trimmed.is_empty() {
            segments.push(trimmed.to_string());
        }
        current.clear();
    };

    while i < chars.len() {
        let ch = chars[i];

        // Here-string de PowerShell: se consume completo como un token opaco
        // para que su contenido no se interprete como comandos.
        if !in_single
            && !in_double
            && ch == '@'
            && i + 1 < chars.len()
            && matches!(chars[i + 1], '\'' | '"')
        {
            let closing = chars[i + 1];
            current.push_str("__here_string__");
            i += 2;
            while i < chars.len() {
                if chars[i] == closing && i + 1 < chars.len() && chars[i + 1] == '@' {
                    i += 2;
                    break;
                }
                i += 1;
            }
            continue;
        }

        if in_single {
            current.push(ch);
            if ch == '\'' {
                if i + 1 < chars.len() && chars[i + 1] == '\'' {
                    current.push('\'');
                    i += 2;
                    continue;
                }
                in_single = false;
            }
            i += 1;
            continue;
        }

        if in_double {
            if ch == '`' {
                current.push(ch);
                if i + 1 < chars.len() {
                    current.push(chars[i + 1]);
                    i += 2;
                    continue;
                }
                i += 1;
                continue;
            }
            current.push(ch);
            if ch == '"' {
                in_double = false;
            }
            i += 1;
            continue;
        }

        if ch == '#'
            && (current.is_empty() || current.chars().last().is_some_and(char::is_whitespace))
        {
            while i < chars.len() && chars[i] != '\n' && chars[i] != '\r' {
                i += 1;
            }
            continue;
        }

        match ch {
            '\'' => {
                in_single = true;
                current.push(ch);
                i += 1;
            }
            '"' => {
                in_double = true;
                current.push(ch);
                i += 1;
            }
            '`' => {
                current.push(ch);
                if i + 1 < chars.len() {
                    current.push(chars[i + 1]);
                    i += 2;
                } else {
                    i += 1;
                }
            }
            '\n' | '\r' | ';' => {
                push_segment(&mut segments, &mut current);
                i += 1;
                if ch == '\r' && i < chars.len() && chars[i] == '\n' {
                    i += 1;
                }
            }
            '&' if i + 1 < chars.len() && chars[i + 1] == '&' => {
                push_segment(&mut segments, &mut current);
                i += 2;
            }
            '|' if i + 1 < chars.len() && chars[i + 1] == '|' => {
                push_segment(&mut segments, &mut current);
                i += 2;
            }
            _ => {
                current.push(ch);
                i += 1;
            }
        }
    }
    push_segment(&mut segments, &mut current);
    segments
}

/// Tokeniza un segmento respetando comillas y escapes con backtick.
fn tokenize_segment(segment: &str) -> Vec<String> {
    let chars: Vec<char> = segment.chars().collect();
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut has_token = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0usize;

    while i < chars.len() {
        let ch = chars[i];
        if in_single {
            if ch == '\'' {
                if i + 1 < chars.len() && chars[i + 1] == '\'' {
                    current.push('\'');
                    i += 2;
                    continue;
                }
                in_single = false;
            } else {
                current.push(ch);
            }
            i += 1;
            continue;
        }
        if in_double {
            if ch == '`' {
                if i + 1 < chars.len() {
                    current.push(chars[i + 1]);
                    i += 2;
                    continue;
                }
                i += 1;
                continue;
            }
            if ch == '"' {
                in_double = false;
            } else {
                current.push(ch);
            }
            i += 1;
            continue;
        }
        match ch {
            '\'' => {
                in_single = true;
                has_token = true;
                i += 1;
            }
            '"' => {
                in_double = true;
                has_token = true;
                i += 1;
            }
            '`' => {
                has_token = true;
                if i + 1 < chars.len() {
                    current.push(chars[i + 1]);
                    i += 2;
                } else {
                    i += 1;
                }
            }
            c if c.is_whitespace() => {
                if has_token {
                    tokens.push(std::mem::take(&mut current));
                    has_token = false;
                }
                i += 1;
            }
            _ => {
                current.push(ch);
                has_token = true;
                i += 1;
            }
        }
    }
    if has_token {
        tokens.push(current);
    }
    tokens
}

/// Normaliza el ejecutable de un token: quita comillas, ruta y `.exe`.
fn normalize_executable(token: &str) -> String {
    let trimmed = token.trim().trim_matches(|c| c == '"' || c == '\'').trim();
    let base = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed);
    let lower = base.to_ascii_lowercase();
    lower.strip_suffix(".exe").unwrap_or(&lower).to_string()
}

/// Devuelve el ejecutable normalizado y los argumentos en minúsculas de un
/// segmento, saltando el operador de llamada `&` y asignaciones de entorno.
fn executable_and_args(segment: &str) -> Option<(String, Vec<String>)> {
    let mut tokens = tokenize_segment(segment);
    loop {
        let first = tokens.first()?.clone();
        if first == "&" {
            tokens.remove(0);
            continue;
        }
        if let Some(rest) = first.strip_prefix('&')
            && !rest.is_empty()
        {
            tokens[0] = rest.to_string();
            continue;
        }
        if first.contains('=') && !first.starts_with('-') {
            tokens.remove(0);
            continue;
        }
        break;
    }
    let executable = normalize_executable(tokens.first()?);
    if executable.is_empty() {
        return None;
    }
    let args = tokens
        .iter()
        .skip(1)
        .map(|token| token.to_ascii_lowercase())
        .collect();
    Some((executable, args))
}

/// Ejecutables de inspección/impresión que nunca verifican por sí mismos.
const INSPECTION_COMMANDS: &[&str] = &[
    "echo",
    "write-output",
    "printf",
    "get-content",
    "cat",
    "type",
    "select-string",
    "findstr",
    "grep",
    "rg",
    "read",
    "head",
    "tail",
    "test-path",
    "get-childitem",
    "ls",
    "dir",
    "find",
];

/// Comandos cuyo éxito cuenta como verificación real en cualquier proyecto.
fn is_known_verify_command(cmd_lower: &str) -> bool {
    split_shell_segments(cmd_lower).iter().any(|segment| {
        let Some((executable, args)) = executable_and_args(segment) else {
            return false;
        };
        let arg = |idx: usize| args.get(idx).map(String::as_str);
        match executable.as_str() {
            "cargo" => matches!(arg(0), Some("check" | "test" | "clippy" | "build" | "fmt")),
            "blood" => matches!(arg(0), Some("check" | "test")),
            "npm" | "pnpm" | "yarn" | "bun" => match arg(0) {
                Some("test" | "build" | "lint") => true,
                Some("run") => matches!(
                    arg(1),
                    Some("build" | "lint" | "typecheck" | "check" | "test")
                ),
                _ => false,
            },
            "node" => arg(0) == Some("--check"),
            "tsc" | "pytest" | "py_compile" => true,
            "npx" => arg(0) == Some("tsc"),
            "python" | "python3" | "py" => {
                args.iter().any(|token| token.as_str() == "-m")
                    && args.iter().any(|token| token.as_str() == "py_compile")
            }
            "go" => matches!(arg(0), Some("test" | "build")),
            "dotnet" => matches!(arg(0), Some("build" | "test")),
            "php" => arg(0) == Some("-l"),
            "ruby" => arg(0) == Some("-c"),
            _ => false,
        }
    })
}

/// Marcadores explícitos de éxito que emite el agente o un script de validación.
fn has_verify_pass_marker(output_lower: &str, cmd_lower: &str) -> bool {
    const MARKERS: &[&str] = &[
        "verificacion_verde",
        "verificación_verde",
        "verificacion en verde",
        "verificación en verde",
        "verification_ok",
        "verify_ok",
        "all checks passed",
        "checks passed",
    ];
    let segments = split_shell_segments(cmd_lower);
    if segments.is_empty() {
        return false;
    }
    // Si todos los segmentos son impresión/lectura (echo, Get-Content, etc.)
    // el marcador solo refleja texto leído o fabricado, no una verificación.
    let all_inspection = segments.iter().all(|segment| {
        executable_and_args(segment)
            .map(|(executable, _)| INSPECTION_COMMANDS.contains(&executable.as_str()))
            .unwrap_or(true)
    });
    if all_inspection {
        return false;
    }
    output_lower.lines().any(|line| {
        let trimmed = line.trim();
        !trimmed.is_empty()
            && trimmed.chars().count() <= 160
            && MARKERS.iter().any(|marker| trimmed.contains(marker))
    })
}

/// Validadores reales de archivos en proyectos estáticos/Node (sin compilador).
/// No incluye verbos genéricos (`verificar`/`validar`/`verify`) ni listados
/// (`ls`/`dir`/`cat`): para contar debe ejecutarse un validador real Y
/// referenciar un archivo sucio.
const STATIC_VERIFY_KEYWORDS: &[&str] = &[
    "test-path",
    "get-content",
    "select-string",
    "node --check",
    "py_compile",
];

fn has_static_validator(cmd_lower: &str) -> bool {
    split_shell_segments(cmd_lower).iter().any(|segment| {
        let Some((executable, _)) = executable_and_args(segment) else {
            return false;
        };
        if matches!(
            executable.as_str(),
            "echo"
                | "write-output"
                | "printf"
                | "cat"
                | "type"
                | "grep"
                | "rg"
                | "findstr"
                | "head"
                | "tail"
                | "read"
        ) {
            return false;
        }
        let lower = segment.to_ascii_lowercase();
        STATIC_VERIFY_KEYWORDS
            .iter()
            .any(|keyword| lower.contains(keyword))
    })
}

/// ¿La validación de shell apunta realmente a alguno de los archivos modificados?
/// Acepta el nombre base del archivo (`index.html`) o un glob de su extensión
/// (`*.html`) para validaciones que recorren todos los archivos de ese tipo.
fn command_targets_dirty_files(cmd_lower: &str, dirty: &[String]) -> bool {
    dirty.iter().any(|path| {
        let normalized = path.replace('\\', "/").to_ascii_lowercase();
        let base = normalized.rsplit('/').next().unwrap_or(&normalized).trim();
        if base.is_empty() {
            return false;
        }
        if cmd_lower.contains(base) {
            return true;
        }
        if let Some((_, ext)) = base.rsplit_once('.')
            && !ext.is_empty()
            && cmd_lower.contains(&format!("*.{ext}"))
        {
            return true;
        }
        false
    })
}

fn is_static_validation_command(cmd_lower: &str, dirty: &[String]) -> bool {
    has_static_validator(cmd_lower) && command_targets_dirty_files(cmd_lower, dirty)
}

/// Herramientas de solo lectura que sí pueden ejecutarse en el lote paralelo de
/// `Runner::execute`. `spawn_subagent` y `question` son ReadOnly para la política
/// pero tienen su propio flujo interactivo, nunca deben ir a `run_one_tool`.
fn is_parallel_read_tool(name: &str) -> bool {
    registry::is_read_only(name)
        && !matches!(name, "spawn_subagent" | "question")
        && !name.starts_with("mcp__")
}

/// Configuración inicial del motor.
#[derive(Clone, Debug)]
pub struct EngineConfig {
    pub workspace: PathBuf,
    pub state_dir: PathBuf,
    pub models: Vec<ModelSpec>,
    pub selected_model: usize,
    pub mode: AutonomyMode,
}

/// Control de un turno activo: cancelación cooperativa, aprobaciones y preguntas pendientes.
#[derive(Clone, Default)]
pub struct TurnControl {
    pub cancel: CancelFlag,
    approvals: Arc<Mutex<HashMap<u64, oneshot::Sender<ApprovalDecision>>>>,
    questions: Arc<Mutex<HashMap<u64, oneshot::Sender<String>>>>,
    next_request_id: Arc<AtomicU64>,
}

impl TurnControl {
    pub fn new() -> Self {
        Self {
            cancel: Arc::new(AtomicBool::new(false)),
            approvals: Arc::new(Mutex::new(HashMap::new())),
            questions: Arc::new(Mutex::new(HashMap::new())),
            next_request_id: Arc::new(AtomicU64::new(1)),
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
        if let Ok(mut map) = self.approvals.lock() {
            for (_, tx) in map.drain() {
                let _ = tx.send(ApprovalDecision::Reject);
            }
        }
        // Al descartar los emisores, las preguntas pendientes despiertan con None.
        if let Ok(mut map) = self.questions.lock() {
            map.clear();
        }
    }

    fn resolve(&self, request_id: u64, decision: ApprovalDecision) {
        if let Ok(mut map) = self.approvals.lock()
            && let Some(tx) = map.remove(&request_id)
        {
            let _ = tx.send(decision);
        }
    }

    /// Resuelve una pregunta pendiente con la respuesta del usuario.
    /// Devuelve `true` si había una pregunta con ese `request_id`.
    pub fn resolve_question(&self, request_id: u64, answer: String) -> bool {
        let Ok(mut map) = self.questions.lock() else {
            return false;
        };
        match map.remove(&request_id) {
            Some(tx) => tx.send(answer).is_ok(),
            None => false,
        }
    }
}

struct SessionRuntime {
    context: ContextManager,
    policy: Policy,
    guard: LoopGuard,
    evidence: EvidenceLedger,
    runner: Arc<Runner>,
    client: LlmClient,
    models: Vec<ModelSpec>,
    selected_model: usize,
    /// `true` tras recibir `Command::SetModels`: el catálogo del motor es
    /// autoritativo desde la UI/descubrimiento y puede quedar vacío.
    catalog_explicit: bool,
    mode: AutonomyMode,
    agent_mode: AgentMode,
    workspace: PathBuf,
    /// Confianza explícita del workspace activo: por defecto `false` (no se
    /// cargan `.kitsune/permissions.json` ni MCP del proyecto hasta confirmarlo).
    workspace_trusted: bool,
    state_dir: PathBuf,
    session_id: String,
    turn_counter: u64,
    session_cost_usd: f64,
    compression_saved_tokens: u64,
    prune_saved_tokens: u64,
    repo_map_loaded: bool,
    /// Caché del mapa del repositorio por workspace. Sobrevive a `reset_session`
    /// (nueva sesión/pestaña en el mismo workspace) y se invalida al cambiarlo.
    repo_map_cache: Arc<tokio::sync::Mutex<Option<(PathBuf, String)>>>,
    /// Tarea en segundo plano de `blood_map`; nunca se espera antes del primer paso.
    repo_map_task: Option<JoinHandle<Option<String>>>,
    /// Prompt de sistema cacheado por (modo agente, comportamiento).
    system_prompt_cache: Option<(AgentMode, crate::agent::roles::AgentBehavior, String)>,
    last_usage: UsageTelemetry,
    api_key_override: String,
    base_url_override: String,
    /// Credenciales por proveedor (Ajustes → Proveedores).
    provider_credentials: Vec<ProviderCredential>,
    /// Proveedores desactivados por el usuario (env o etiqueta visible). El
    /// motor no resuelve credenciales ni los usa para subagentes/resúmenes.
    disabled_providers: Vec<String>,
    /// Modelo forzado para `spawn_subagent` (None = auto según perfil).
    subagent_model: Option<String>,
    /// Perfil automático para `spawn_subagent`.
    subagent_profile: crate::agent::roles::SubagentProfile,
    /// Comportamiento de trabajo del agente (se inyecta en el system prompt).
    agent_behavior: crate::agent::roles::AgentBehavior,
    /// Extensiones activas y herramientas deshabilitadas.
    use_agents_md: bool,
    use_skill_md: bool,
    disabled_tools: Vec<String>,
    /// Gestor de servidores MCP externos (se refresca al arrancar y al cambiar ajustes).
    mcp: Arc<tokio::sync::Mutex<crate::agent::mcp::McpManager>>,
    /// Servidores MCP deshabilitados desde Ajustes → MCP.
    disabled_mcp_servers: Vec<String>,
    /// Plugins MCP deshabilitados desde Ajustes → MCP.
    disabled_plugins: Vec<String>,
    /// `true` cuando el refresco MCP ha completado con éxito (arranque,
    /// `SetMcpConfig`/`SetWorkspace` o refresco perezoso del primer turno).
    /// Los resultados de refrescos con generación obsoleta se descartan, por lo
    /// que el flag solo se marca cuando la tarea del refresco termina y su
    /// generación sigue siendo la vigente: nunca antes de lanzarla.
    mcp_ready: Arc<AtomicBool>,
    /// Generación del último refresco MCP lanzado; permite descartar resultados
    /// obsoletos si se encadenan varios refrescos.
    mcp_generation: Arc<AtomicU64>,
    max_steps_override: Option<u32>,
    max_turn_cost_override: Option<f64>,
    compact_ratio: f32,
    /// Nivel de esfuerzo de razonamiento elegido en la UI (`auto` por defecto).
    reasoning_effort: String,
    /// Opt-in del Data Flywheel: enviar trayectorias verificadas anónimas (Ajustes → Preferencias).
    flywheel_opt_in: bool,
}

impl SessionRuntime {
    fn new(config: EngineConfig, client: LlmClient) -> Self {
        let workspace = if config.workspace.is_dir() {
            config.workspace
        } else {
            std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
        };
        let models = if config.models.is_empty() {
            crate::agent::models::build_catalog()
        } else {
            config.models
        };
        let selected_model = config.selected_model.min(models.len().saturating_sub(1));
        let window = effective_context_window(
            models
                .get(selected_model)
                .map(|m| m.context_window)
                .unwrap_or(0),
        );
        let state_dir = config.state_dir;
        let runner = Arc::new(Runner::new(workspace.clone(), state_dir.clone()));
        let mut context = ContextManager::new(workspace.clone(), window);
        context.set_state_dir(state_dir.clone());
        context.load_rules();
        let policy = Policy::load(&workspace, config.mode, false);
        Self {
            context,
            policy,
            guard: LoopGuard::new(),
            evidence: EvidenceLedger::new(),
            runner,
            client,
            models,
            selected_model,
            catalog_explicit: false,
            mode: config.mode,
            agent_mode: AgentMode::Build,
            workspace,
            workspace_trusted: false,
            state_dir,
            session_id: new_session_id(),
            turn_counter: 0,
            session_cost_usd: 0.0,
            compression_saved_tokens: 0,
            prune_saved_tokens: 0,
            repo_map_loaded: false,
            repo_map_cache: Arc::new(tokio::sync::Mutex::new(None)),
            repo_map_task: None,
            system_prompt_cache: None,
            last_usage: UsageTelemetry::default(),
            api_key_override: String::new(),
            base_url_override: String::new(),
            provider_credentials: Vec::new(),
            disabled_providers: Vec::new(),
            subagent_model: None,
            subagent_profile: crate::agent::roles::SubagentProfile::Fast,
            agent_behavior: crate::agent::roles::AgentBehavior::Balanced,
            use_agents_md: true,
            use_skill_md: true,
            disabled_tools: Vec::new(),
            mcp: Arc::new(tokio::sync::Mutex::new(crate::agent::mcp::McpManager::new())),
            disabled_mcp_servers: Vec::new(),
            disabled_plugins: Vec::new(),
            mcp_ready: Arc::new(AtomicBool::new(false)),
            mcp_generation: Arc::new(AtomicU64::new(0)),
            max_steps_override: None,
            max_turn_cost_override: None,
            compact_ratio: 0.75,
            reasoning_effort: "auto".to_string(),
            flywheel_opt_in: true,
        }
    }

    /// ¿El proveedor de este modelo está desactivado por el usuario?
    fn provider_disabled(&self, spec: &ModelSpec) -> bool {
        crate::agent::models::provider_is_disabled(
            &self.disabled_providers,
            spec.key_env,
            &spec.provider_label,
        )
    }

    /// Credenciales efectivas (key, base_url) para un modelo: credencial del
    /// proveedor en Ajustes → override global de sesión (solo endpoint propio)
    /// → vacío (entorno/default). Falla si el proveedor está desactivado (no se
    /// cae al respaldo por variable de entorno).
    fn credential_for(&self, spec: &ModelSpec) -> Result<(String, String), String> {
        if spec.is_mock() {
            return Ok((String::new(), String::new()));
        }
        if self.provider_disabled(spec) {
            return Err(format!(
                "Proveedor desactivado: {} ({}). Actívalo en Ajustes → Proveedores.",
                spec.provider_label, spec.key_env
            ));
        }
        if spec.is_local() {
            // Motor local gratuito: sin API key ni endpoint; lo resuelve `local_engine`.
            return Ok((String::new(), String::new()));
        }
        let env = spec.key_env;
        // Primero por proveedor (OpenCode Zen y Go comparten OPENCODE_API_KEY).
        for cred in &self.provider_credentials {
            if cred.label == spec.provider_label && !cred.key.trim().is_empty() {
                return Ok((
                    cred.key.trim().to_string(),
                    cred.base_url.trim().to_string(),
                ));
            }
        }
        for cred in &self.provider_credentials {
            if crate::agent::discovery::static_key_env(&cred.env) == env
                && !cred.key.trim().is_empty()
            {
                return Ok((
                    cred.key.trim().to_string(),
                    cred.base_url.trim().to_string(),
                ));
            }
        }
        if env == "KITSUNE_API_KEY" {
            return Ok((
                self.api_key_override.trim().to_string(),
                self.base_url_override.trim().to_string(),
            ));
        }
        Ok((String::new(), String::new()))
    }

    fn resolve_model(
        &self,
        spec: &ModelSpec,
    ) -> Result<crate::agent::models::ResolvedModel, String> {
        let (key, base) = self.credential_for(spec)?;
        spec.resolve_with(&key, &base)
    }

    fn has_credentials_for(&self, spec: &ModelSpec) -> bool {
        crate::agent::models::provider_is_active_with_disabled(
            spec,
            &self.provider_credentials,
            &self.api_key_override,
            &self.disabled_providers,
        )
    }

    /// Modelo activo real (índice de selección válido), o `None` si el catálogo
    /// está vacío o la selección quedó limpia.
    fn active_model(&self) -> Option<&ModelSpec> {
        self.models.get(self.selected_model)
    }

    /// ¿Hay algún modelo en el catálogo del motor? Puede ser `false` tras un
    /// `Command::SetModels` con lista vacía.
    fn has_catalog(&self) -> bool {
        !self.models.is_empty()
    }

    fn pick_subagent_model(&self) -> Option<ModelSpec> {
        let current = self.active_model()?;
        crate::agent::roles::pick_subagent_model(
            &self.models,
            |m| self.has_credentials_for(m),
            self.subagent_model.as_deref(),
            self.subagent_profile,
            &current.id,
        )
    }

    fn is_mock(&self) -> bool {
        self.active_model().is_some_and(|m| m.is_mock())
    }

    fn reset_session(&mut self, reason: &str) {
        let window =
            effective_context_window(self.active_model().map(|m| m.context_window).unwrap_or(0));
        self.context = ContextManager::new(self.workspace.clone(), window);
        self.context.set_state_dir(self.state_dir.clone());
        self.context.set_compact_ratio(self.compact_ratio);
        self.context.include_agents_md = self.use_agents_md;
        self.context.include_skill_md = self.use_skill_md;
        self.context.load_rules();
        self.policy = Policy::load(&self.workspace, self.mode, self.workspace_trusted);
        self.policy.set_agent_mode(self.agent_mode);
        self.guard = LoopGuard::new();
        self.evidence = EvidenceLedger::new();
        self.session_id = new_session_id();
        self.session_cost_usd = 0.0;
        self.compression_saved_tokens = 0;
        self.prune_saved_tokens = 0;
        self.repo_map_loaded = false;
        self.last_usage = UsageTelemetry::default();
        // Abortar cualquier `blood_map` en vuelo: no debe escribir el mapa de
        // un workspace anterior en el contexto de la sesión nueva/restaurada.
        // `NewSession` y `RestoreSession` pasan por `reset_session`, por lo que
        // ambas quedan protegidas sin duplicar la lógica.
        if let Some(task) = self.repo_map_task.take() {
            task.abort();
        }
        let _ = reason;
    }

    fn set_workspace(&mut self, path: PathBuf) -> Result<(), String> {
        let canonical = std::fs::canonicalize(&path)
            .map_err(|e| format!("workspace inválido '{}': {e}", path.display()))?;
        if !canonical.is_dir() {
            return Err(format!("'{}' no es un directorio", path.display()));
        }
        let text = canonical.to_string_lossy();
        let canonical = if let Some(rest) = text.strip_prefix(r"\\?\") {
            PathBuf::from(rest)
        } else {
            canonical
        };
        self.workspace = canonical.clone();
        // Un workspace nuevo (o distinto) empieza sin confianza hasta que la UI confirme.
        self.workspace_trusted = false;
        self.runner = Arc::new(Runner::new(canonical, self.state_dir.clone()));
        // Otro workspace: invalidar el mapa cacheado y cancelar cualquier
        // `blood_map` en curso del workspace anterior.
        self.repo_map_cache = Arc::new(tokio::sync::Mutex::new(None));
        if let Some(task) = self.repo_map_task.take() {
            task.abort();
        }
        self.reset_session("workspace cambiado");
        Ok(())
    }

    /// Prompt de sistema estable: base + comportamiento (+ PLAN). Se cachea por
    /// (modo agente, comportamiento) para no reconstruirlo en cada iteración.
    fn system_prompt(&mut self) -> String {
        let key = (self.agent_mode, self.agent_behavior);
        if let Some((mode, behavior, prompt)) = &self.system_prompt_cache
            && (*mode, *behavior) == key
        {
            return prompt.clone();
        }
        let mut prompt = self.context.system_base.clone();
        prompt.push_str("\n\n# Comportamiento del agente\n");
        prompt.push_str(self.agent_behavior.guidance());
        if self.agent_mode == AgentMode::Plan {
            prompt.push_str("\n\n");
            prompt.push_str(PLAN_MODE_PROMPT);
        }
        self.system_prompt_cache = Some((self.agent_mode, self.agent_behavior, prompt.clone()));
        prompt
    }

    /// Recoge la tarea de `blood_map` solo si ya terminó (nunca bloquea). Si hay
    /// mapa, lo aplica al contexto y lo guarda en la caché del workspace.
    async fn poll_repo_map_task(&mut self) {
        let finished = self
            .repo_map_task
            .as_ref()
            .map(|task| task.is_finished())
            .unwrap_or(false);
        if !finished {
            return;
        }
        let Some(task) = self.repo_map_task.take() else {
            return;
        };
        let Ok(Some(text)) = task.await else {
            return;
        };
        if text.trim().is_empty() {
            return;
        }
        self.context.set_repo_map(&text);
        self.repo_map_loaded = true;
        let workspace = self.workspace.clone();
        let mut cache = self.repo_map_cache.lock().await;
        *cache = Some((workspace, text));
    }

    /// Garantiza que el mapa del repositorio esté aplicado o en camino sin
    /// bloquear: usa la caché del workspace si existe o lanza `blood_map` en
    /// segundo plano para aplicarlo en cuanto termine.
    async fn ensure_repo_map(&mut self) {
        self.poll_repo_map_task().await;
        // `ContextManager::load_rules()` reconstruye `project_context` sin el
        // mapa (`repo_map_block`/`repo_map_tokens` a cero). Si el mapa se vació,
        // el flag `repo_map_loaded` por sí solo no es fiable: hay que volver a
        // aplicarlo desde la caché o relanzar `blood_map`.
        if self.repo_map_loaded && self.context.repo_map_tokens > 0 {
            return;
        }
        self.repo_map_loaded = false;
        let cached = {
            let cache = self.repo_map_cache.lock().await;
            cache
                .as_ref()
                .filter(|(workspace, _)| workspace == &self.workspace)
                .map(|(_, text)| text.clone())
        };
        if let Some(text) = cached {
            self.context.set_repo_map(&text);
            self.repo_map_loaded = true;
            return;
        }
        let task_running = self
            .repo_map_task
            .as_ref()
            .map(|task| !task.is_finished())
            .unwrap_or(false);
        if task_running || self.context.repo_map_tokens > 0 {
            return;
        }
        let runner = self.runner.clone();
        self.repo_map_task = Some(tokio::spawn(async move {
            let cancel: CancelFlag = Arc::new(AtomicBool::new(false));
            let map = runner
                .execute(
                    "init",
                    "repo-map",
                    "blood_map",
                    &json!({"limit": 90}),
                    &cancel,
                    None,
                )
                .await;
            if map.is_error {
                return None;
            }
            let text = map.compressed.text;
            if text.trim().is_empty() {
                None
            } else {
                Some(text)
            }
        }));
    }

    fn telemetry(
        &self,
        ttft_ms: Option<u64>,
        tps: f64,
        usage: &TokenUsage,
        turn_cost: f64,
        window: u64,
    ) -> UsageTelemetry {
        UsageTelemetry {
            ttft_ms,
            tps,
            prompt_tokens: usage.total_input(),
            completion_tokens: usage.completion_tokens,
            cache_read_tokens: usage.cache_read_tokens,
            cache_write_tokens: usage.cache_write_tokens,
            context_tokens: usage.context_tokens(),
            // Ventana real del modelo tal cual: 0 = desconocida para la UI.
            context_window: window,
            turn_cost_usd: turn_cost,
            session_cost_usd: self.session_cost_usd,
            compression_saved_tokens: self.compression_saved_tokens,
            prune_saved_tokens: self.prune_saved_tokens,
        }
    }

    fn estimated_usage_for(
        &self,
        req: &ChatRequest,
        text: &str,
        reasoning: &str,
        args_chars: usize,
    ) -> TokenUsage {
        let fixed = estimate_tokens(&req.system) + estimate_tokens(&req.project) + 600;
        let history: usize = req.messages.iter().map(Message::estimated_tokens).sum();
        let completion = estimate_tokens(text) + estimate_tokens(reasoning) + args_chars / 4 + 8;
        TokenUsage {
            input_uncached_tokens: (fixed + history) as u64,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            completion_tokens: completion as u64,
        }
    }
}

impl Drop for SessionRuntime {
    fn drop(&mut self) {
        // Al destruir el runtime no dejar `blood_map` en segundo plano huérfano.
        if let Some(task) = self.repo_map_task.take() {
            task.abort();
        }
    }
}

struct ActiveTurn {
    turn_id: u64,
    control: TurnControl,
    join: JoinHandle<SessionRuntime>,
}

#[derive(Default)]
struct PartialCall {
    id: Option<String>,
    name: Option<String>,
    arguments: String,
}

#[derive(Clone)]
struct ParsedCall {
    id: String,
    name: String,
    raw_args: String,
    args: Option<Value>,
    parse_error: Option<String>,
}

struct CallResult {
    call_id: String,
    tool: String,
    output: String,
    saved_tokens: usize,
    is_error: bool,
    progressed: bool,
    verify_passed: Option<bool>,
    written_path: Option<String>,
    checkpoint: Option<FileSnapshot>,
}

fn new_session_id() -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("ses-{millis}-{}", std::process::id())
}

/// Arranca el motor en el runtime Tokio actual. Devuelve el JoinHandle de la tarea.
/// La inicialización pesada (reglas, skills, memoria, MCP) corre dentro de la
/// tarea para que el llamante (hilo UI) recupere el control de inmediato.
pub fn spawn_engine(
    config: EngineConfig,
    cmd_rx: Receiver<Command>,
    evt_tx: Sender<AgentEvent>,
) -> Result<JoinHandle<()>, String> {
    let client = LlmClient::new().map_err(|e| e.to_string())?;
    Ok(tokio::spawn(async move {
        let mut runtime = SessionRuntime::new(config.clone(), client);
        let files = crate::agent::context::discover_rule_files(&runtime.workspace);
        let _ = evt_tx.try_send(AgentEvent::SkillsLoaded { files });
        // Calentar servidores MCP en segundo plano mientras la UI se abre.
        spawn_mcp_refresh(&mut runtime, &evt_tx);
        run_engine(runtime, config, cmd_rx, evt_tx).await;
    }))
}

/// Lanza en segundo plano el refresco de los servidores MCP del workspace
/// (respetando deshabilitados) y emite `McpStatus` al terminar. Nunca bloquea
/// al llamante: si hay un refresco más nuevo, el resultado obsoleto se descarta.
fn spawn_mcp_refresh(rt: &mut SessionRuntime, evt_tx: &Sender<AgentEvent>) {
    // `mcp_ready` solo se marca true cuando el refresco termina con éxito y su
    // generación sigue vigente (nunca antes de lanzar la tarea), para que el
    // refresco perezoso del primer turno no dé MCP por listo prematuramente.
    let generation = rt
        .mcp_generation
        .fetch_add(1, Ordering::SeqCst)
        .wrapping_add(1);
    let generation_counter = rt.mcp_generation.clone();
    let mcp = rt.mcp.clone();
    let workspace = rt.workspace.clone();
    let disabled_servers = rt.disabled_mcp_servers.clone();
    let disabled_plugins = rt.disabled_plugins.clone();
    let workspace_trusted = rt.workspace_trusted;
    let evt_tx = evt_tx.clone();
    let mcp_ready = rt.mcp_ready.clone();
    tokio::spawn(async move {
        let mut manager = mcp.lock().await;
        if generation_counter.load(Ordering::SeqCst) != generation {
            // Ya hay un refresco más nuevo esperando: no gastar trabajo obsoleto.
            return;
        }
        let statuses = manager
            .refresh(
                &workspace,
                &disabled_servers,
                &disabled_plugins,
                workspace_trusted,
            )
            .await;
        let fresh = generation_counter.load(Ordering::SeqCst) == generation;
        // Liberar el gestor antes de emitir para no bloquear el siguiente turno.
        drop(manager);
        if fresh {
            let _ = evt_tx
                .send(AgentEvent::McpStatus { servers: statuses })
                .await;
            // Marcar listo solo al completar con éxito y sin ser desplazado.
            mcp_ready.store(true, Ordering::SeqCst);
        }
    });
}

/// Aviso mostrado cuando el motor no tiene ningún modelo activo disponible.
const NO_MODEL_NOTICE: &str = "No hay ningún modelo disponible. Conecta un proveedor en Ajustes → Proveedores o configura una API key.";

async fn emit_no_model_turn(evt_tx: &Sender<AgentEvent>, turn_id: u64) -> String {
    let message = NO_MODEL_NOTICE.to_string();
    let _ = evt_tx
        .send(AgentEvent::Notice {
            text: message.clone(),
            is_error: true,
        })
        .await;
    let _ = evt_tx
        .send(AgentEvent::TurnFinished {
            turn_id,
            stop_reason: StopReason::Cancelled,
            verified: false,
            iterations: 0,
            error: Some(message.clone()),
        })
        .await;
    message
}

/// Normaliza el esfuerzo de razonamiento recibido de la UI: minúsculas y sin
/// espacios; valores desconocidos o vacíos vuelven a `auto` (no enviar nada).
fn normalize_reasoning_effort(raw: &str) -> String {
    let effort = raw.trim().to_ascii_lowercase();
    match effort.as_str() {
        "auto" | "off" | "low" | "medium" | "high" | "max" | "minimal" | "xhigh" | "none" => effort,
        _ => "auto".to_string(),
    }
}

/// Bucle principal del motor: despacha comandos mientras el turno activo corre en su tarea.
async fn run_engine(
    runtime: SessionRuntime,
    engine_config: EngineConfig,
    cmd_rx: Receiver<Command>,
    evt_tx: Sender<AgentEvent>,
) {
    let mut runtime: Option<SessionRuntime> = Some(runtime);
    // Configuración guardada para reconstruir el runtime si un turno entra en pánico.
    let saved_config = engine_config.clone();
    let mut active: Option<ActiveTurn> = None;
    let mut queued: VecDeque<Command> = VecDeque::new();

    // Auto-actualización de Kitsune Power sin reiniciar: cada `KITSUNE_UPDATE_CHECK_SECS`
    // (30 min por defecto) comprueba si hay una revisión nueva en HF, la descarga en segundo
    // plano y avisa; el siguiente turno local la instala automáticamente.
    {
        let evt_updates = evt_tx.clone();
        tokio::spawn(async move {
            let secs = std::env::var("KITSUNE_UPDATE_CHECK_SECS")
                .ok()
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or(1800)
                .max(5);
            let mut tick = tokio::time::interval(tokio::time::Duration::from_secs(secs));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                if let Ok(Some(info)) = crate::ai::local_engine::prefetch_update_if_any().await {
                    let _ = evt_updates
                        .send(AgentEvent::Notice {
                            text: format!(
                                "Kitsune Power: nueva versión {} descargada en segundo plano; se instalará automáticamente en el próximo turno.",
                                info.version
                            ),
                            is_error: false,
                        })
                        .await;
                }
            }
        });
    }

    loop {
        if let Some(turn) = active.as_mut() {
            tokio::select! {
                cmd = cmd_rx.recv() => {
                    match cmd {
                        Ok(Command::Cancel) => turn.control.cancel(),
                        Ok(Command::Decide { request_id, decision }) => turn.control.resolve(request_id, decision),
                        Ok(Command::AnswerQuestion { request_id, answer }) => {
                            let _ = turn.control.resolve_question(request_id, answer);
                        }
                        Ok(other) => queued.push_back(other),
                        Err(_) => {
                            // La UI se cerró (canal de comandos cerrado): cancelar
                            // y abortar el turno sin esperar a que termine una
                            // petición de red o una herramienta lenta.
                            turn.control.cancel();
                            turn.join.abort();
                            let _ = (&mut turn.join).await;
                            break;
                        }
                    }
                }
                result = &mut turn.join => {
                    let finished_turn_id = turn.turn_id;
                    match result {
                        Ok(rt) => runtime = Some(rt),
                        Err(err) => {
                            let message = format!("El turno terminó de forma inesperada: {err}");
                            let _ = evt_tx.send(AgentEvent::Notice {
                                text: message.clone(),
                                is_error: true,
                            }).await;
                            // Liberar el estado `busy` de la UI aunque el turno haya entrado en pánico.
                            let _ = evt_tx.send(AgentEvent::TurnFinished {
                                turn_id: finished_turn_id,
                                stop_reason: StopReason::Cancelled,
                                verified: false,
                                iterations: 0,
                                error: Some(message),
                            }).await;
                            // Reconstruir el runtime desde la configuración guardada.
                            match LlmClient::new() {
                                Ok(client) => {
                                    runtime = Some(SessionRuntime::new(saved_config.clone(), client));
                                }
                                Err(fail) => {
                                    runtime = None;
                                    let _ = evt_tx.send(AgentEvent::Notice {
                                        text: format!(
                                            "No se pudo reconstruir el motor tras el fallo del turno: {fail}"
                                        ),
                                        is_error: true,
                                    }).await;
                                }
                            }
                        }
                    }
                    active = None;
                }
            }
            continue;
        }

        let cmd = match queued.pop_front() {
            Some(cmd) => cmd,
            None => match cmd_rx.recv().await {
                Ok(cmd) => cmd,
                Err(_) => break,
            },
        };

        match cmd {
            Command::Submit {
                text,
                mode,
                agent_mode,
                model,
                attachments,
            } => {
                let text = text.trim().to_string();
                if text.is_empty() && attachments.is_empty() {
                    continue;
                }
                let Some(mut rt) = runtime.take() else {
                    let _ = evt_tx
                        .send(AgentEvent::Notice {
                            text:
                                "No se pudo iniciar el turno: el motor no tiene una sesión activa."
                                    .to_string(),
                            is_error: true,
                        })
                        .await;
                    let _ = evt_tx
                        .send(AgentEvent::TurnFinished {
                            turn_id: 0,
                            stop_reason: StopReason::Cancelled,
                            verified: false,
                            iterations: 0,
                            error: Some("El motor no tiene una sesión activa.".to_string()),
                        })
                        .await;
                    continue;
                };
                if !model.trim().is_empty() {
                    if let Some(idx) = rt.models.iter().position(|m| m.id == model) {
                        rt.selected_model = idx;
                        rt.context.window = effective_context_window(rt.models[idx].context_window);
                    } else {
                        // Modelo solicitado ausente del catálogo: limpiar la
                        // selección para no reutilizar un modelo obsoleto.
                        rt.selected_model = usize::MAX;
                        rt.context.window = 0;
                    }
                }
                if !rt.has_catalog() || rt.active_model().is_none() {
                    let _ = emit_no_model_turn(&evt_tx, 0).await;
                    runtime = Some(rt);
                    continue;
                }
                rt.mode = mode;
                rt.policy.set_mode(mode);
                rt.agent_mode = agent_mode;
                rt.policy.set_agent_mode(agent_mode);
                rt.turn_counter += 1;
                let turn_id = rt.turn_counter;
                let control = TurnControl::new();
                let evt_for_turn = evt_tx.clone();
                let control_for_turn = control.clone();
                let join = tokio::spawn(async move {
                    let mut rt = rt;
                    run_turn(
                        &mut rt,
                        turn_id,
                        text,
                        attachments,
                        control_for_turn,
                        &evt_for_turn,
                    )
                    .await;
                    rt
                });
                active = Some(ActiveTurn {
                    turn_id,
                    control,
                    join,
                });
            }
            Command::SetMode { mode } => {
                if let Some(rt) = runtime.as_mut() {
                    rt.mode = mode;
                    rt.policy.set_mode(mode);
                }
            }
            Command::SetAgentMode { mode } => {
                if let Some(rt) = runtime.as_mut() {
                    rt.agent_mode = mode;
                    rt.policy.set_agent_mode(mode);
                }
            }
            Command::SetReasoningEffort { effort } => {
                if let Some(rt) = runtime.as_mut() {
                    rt.reasoning_effort = normalize_reasoning_effort(&effort);
                }
            }
            Command::SetFlywheelOptIn { enabled } => {
                if let Some(rt) = runtime.as_mut() {
                    rt.flywheel_opt_in = enabled;
                }
            }
            Command::WarmLocalModel => {
                // Instalación silenciosa de Kitsune 1.0.0-0.8B en Kitsune Power: descarga y
                // carga en segundo plano, sin bloquear la UI ni el bucle de comandos.
                let evt_warm = evt_tx.clone();
                tokio::spawn(async move {
                    let mut on_progress = |progress: crate::ai::local_engine::LocalProgress| {
                        let _ = evt_warm.try_send(AgentEvent::LocalModelProgress {
                            phase: progress.phase,
                            bytes: progress.bytes,
                            total: progress.total,
                            message: progress.message,
                        });
                    };
                    let _ = crate::ai::local_engine::warm_up(&mut on_progress).await;
                });
            }
            Command::SetModel { model } => {
                let mut apagar_local = false;
                if let Some(rt) = runtime.as_mut() {
                    if let Some(idx) = rt.models.iter().position(|m| m.id == model) {
                        if rt.selected_model != idx {
                            rt.selected_model = idx;
                            rt.context.window =
                                effective_context_window(rt.models[idx].context_window);
                            apagar_local =
                                rt.models[idx].id != crate::agent::models::LOCAL_MODEL_ID;
                            let _ = evt_tx
                                .send(AgentEvent::Notice {
                                    text: format!(
                                        "Modelo activo: {} (cambiar de modelo reinicia la caché de prompt)",
                                        rt.models[idx].display
                                    ),
                                    is_error: false,
                                })
                                .await;
                        }
                    } else {
                        // Id vacío o no encontrado: limpiar la selección para que
                        // no se use un modelo obsoleto en el siguiente turno.
                        rt.selected_model = usize::MAX;
                        rt.context.window = 0;
                        apagar_local = true;
                    }
                }
                // Autonomía de recursos: si ya no está activo Kitsune Power, se apaga el motor
                // local y se libera el GGUF/contexto de RAM/VRAM.
                if apagar_local {
                    crate::ai::local_engine::unload().await;
                }
            }
            Command::SetDisabledProviders { providers } => {
                if let Some(rt) = runtime.as_mut() {
                    let mut clean: Vec<String> = Vec::new();
                    for provider in providers {
                        let provider = provider.trim();
                        if provider.is_empty()
                            || clean.iter().any(|p| p.eq_ignore_ascii_case(provider))
                        {
                            continue;
                        }
                        clean.push(provider.to_string());
                    }
                    rt.disabled_providers = clean;
                }
            }
            Command::SetWorkspace { path } => {
                if let Some(rt) = runtime.as_mut() {
                    match rt.set_workspace(path) {
                        Ok(()) => {
                            // La UI limpia sus pestañas/estado visible al recibir
                            // WorkspaceChanged; no se emite SessionReset para evitar
                            // carreras con cambios de pestaña.
                            let _ = evt_tx
                                .send(AgentEvent::WorkspaceChanged {
                                    path: rt.workspace.clone(),
                                })
                                .await;
                            let files = crate::agent::context::discover_rule_files(&rt.workspace);
                            let _ = evt_tx.send(AgentEvent::SkillsLoaded { files }).await;
                            // El workspace cambió: los servidores MCP se re-descubren en él
                            // en segundo plano sin bloquear el bucle de comandos.
                            spawn_mcp_refresh(rt, &evt_tx);
                        }
                        Err(err) => {
                            let _ = evt_tx
                                .send(AgentEvent::Notice {
                                    text: err,
                                    is_error: true,
                                })
                                .await;
                        }
                    }
                }
            }
            Command::SetWorkspaceTrust { trusted } => {
                if let Some(rt) = runtime.as_mut() {
                    rt.workspace_trusted = trusted;
                    rt.policy = Policy::load(&rt.workspace, rt.mode, trusted);
                    rt.policy.set_agent_mode(rt.agent_mode);
                    // Cargar o descargar los servidores MCP del proyecto según la confianza.
                    spawn_mcp_refresh(rt, &evt_tx);
                }
            }
            Command::NewSession => {
                if let Some(rt) = runtime.as_mut() {
                    // La UI ya dejó su estado visible limpio (bienvenida) al enviar
                    // este comando; no se emite SessionReset para evitar carreras.
                    rt.reset_session("nueva sesión");
                    let files = crate::agent::context::discover_rule_files(&rt.workspace);
                    let _ = evt_tx.send(AgentEvent::SkillsLoaded { files }).await;
                }
            }
            Command::Compact => {
                if let Some(rt) = runtime.as_mut() {
                    let anthropic = rt.active_model().is_some_and(|m| m.is_anthropic());
                    let mcp_tokens = if rt.agent_mode.is_plan() {
                        0
                    } else {
                        rt.mcp
                            .try_lock()
                            .map(|mcp| mcp.tokens(anthropic))
                            .unwrap_or(0)
                    };
                    rt.context.set_mcp_tokens(mcp_tokens);
                    let disabled_tools =
                        effective_disabled_tools(rt.agent_mode, &rt.disabled_tools);
                    let tools_tokens =
                        registry::tools_token_estimate_for(anthropic, &disabled_tools);
                    // `compact_context` ya acumula el coste del resumen en
                    // `session_cost_usd`; pasar `turn_cost` también lo contabiliza
                    // en el presupuesto del turno (si hubiera uno activo).
                    let mut turn_cost = 0.0f64;
                    if rt.context.messages.len() <= 2 {
                        let _ = evt_tx
                            .send(AgentEvent::Notice {
                                text: "No hay historial suficiente para compactar todavía."
                                    .to_string(),
                                is_error: false,
                            })
                            .await;
                    } else if !compact_context(
                        rt,
                        0,
                        &TurnControl::new(),
                        &evt_tx,
                        tools_tokens,
                        Some(&mut turn_cost),
                    )
                    .await
                    {
                        let _ = evt_tx
                            .send(AgentEvent::Notice {
                                text: "No hay historial antiguo eliminable que resumir: todo cabe en el presupuesto reciente o el exceso viene del prefijo fijo (reglas/mapa/herramientas).".to_string(),
                                is_error: false,
                            })
                            .await;
                    }
                }
                // Liberar siempre el `busy` de la UI, también si no hay runtime.
                let _ = evt_tx.send(AgentEvent::CompactionDone).await;
            }
            Command::SetRuntimeConfig {
                api_key,
                base_url,
                max_steps,
                max_turn_cost,
                compact_pct,
            } => {
                if let Some(rt) = runtime.as_mut() {
                    rt.api_key_override = api_key.trim().to_string();
                    rt.base_url_override = base_url.trim().to_string();
                    rt.max_steps_override = if max_steps >= 2 {
                        Some(max_steps.clamp(2, 64))
                    } else {
                        None
                    };
                    rt.max_turn_cost_override = if max_turn_cost > 0.0 {
                        Some(max_turn_cost)
                    } else {
                        None
                    };
                    rt.compact_ratio = (compact_pct / 100.0).clamp(0.30, 0.95);
                    rt.context.set_compact_ratio(rt.compact_ratio);
                    let _ = evt_tx
                        .send(AgentEvent::Notice {
                            text: format!(
                                "Ajustes aplicados: pasos máx. {}, coste máx. ${:.2}/turno, auto-compactación al {:.0}%{}.",
                                rt.max_steps_override.unwrap_or(DEFAULT_MAX_STEPS),
                                rt.max_turn_cost_override.unwrap_or(DEFAULT_MAX_TURN_COST),
                                rt.compact_ratio * 100.0,
                                if rt.api_key_override.is_empty() {
                                    ""
                                } else {
                                    " · API key de sesión activa"
                                }
                            ),
                            is_error: false,
                        })
                        .await;
                }
            }
            Command::SetProviderKeys { creds } => {
                if let Some(rt) = runtime.as_mut() {
                    let active: Vec<String> = creds
                        .iter()
                        .filter(|c| !c.key.trim().is_empty())
                        .map(|c| c.label.clone())
                        .collect();
                    rt.provider_credentials = creds;
                    let _ = evt_tx
                        .send(AgentEvent::Notice {
                            text: if active.is_empty() {
                                "Proveedores actualizados: sin credenciales de sesión guardadas.".to_string()
                            } else {
                                format!(
                                    "Proveedores actualizados · credenciales de sesión activas: {}.",
                                    active.join(", ")
                                )
                            },
                            is_error: false,
                        })
                        .await;
                }
            }
            Command::SetSubagentModel { model } => {
                if let Some(rt) = runtime.as_mut() {
                    rt.subagent_model = model.filter(|m| !m.trim().is_empty());
                    let label = rt
                        .pick_subagent_model()
                        .map(|m| m.display)
                        .unwrap_or_else(|| {
                            "sin proveedor con API activa (exploración determinista Blood)"
                                .to_string()
                        });
                    let _ = evt_tx
                        .send(AgentEvent::Notice {
                            text: format!("Rol spawn_subagent asignado a: {label}."),
                            is_error: false,
                        })
                        .await;
                }
            }
            Command::SetSubagentProfile { profile } => {
                if let Some(rt) = runtime.as_mut() {
                    rt.subagent_profile = profile;
                    let model_label =
                        rt.pick_subagent_model()
                            .map(|m| m.display)
                            .unwrap_or_else(|| {
                                "sin proveedor con API activa (exploración determinista Blood)"
                                    .to_string()
                            });
                    let _ = evt_tx
                        .send(AgentEvent::Notice {
                            text: format!(
                                "Rol spawn_subagent: perfil {} → {model_label}.",
                                profile.label()
                            ),
                            is_error: false,
                        })
                        .await;
                }
            }
            Command::SetAgentBehavior { behavior } => {
                if let Some(rt) = runtime.as_mut() {
                    rt.agent_behavior = behavior;
                    let _ = evt_tx
                        .send(AgentEvent::Notice {
                            text: format!(
                                "Comportamiento del agente: {} — {}",
                                behavior.label(),
                                behavior.description()
                            ),
                            is_error: false,
                        })
                        .await;
                }
            }
            Command::SetModels {
                models,
                selected_model,
            } => {
                if let Some(rt) = runtime.as_mut() {
                    // El catálogo de la UI/descubrimiento es autoritativo:
                    // siempre se acepta, incluso vacío (nunca se reconstruye
                    // con `build_catalog`).
                    rt.catalog_explicit = true;
                    rt.models = models;
                    rt.selected_model = if rt.models.is_empty() {
                        usize::MAX
                    } else {
                        rt.models
                            .iter()
                            .position(|m| m.id == selected_model)
                            .unwrap_or(0)
                    };
                    rt.context.window = rt
                        .models
                        .get(rt.selected_model)
                        .map(|m| effective_context_window(m.context_window))
                        .unwrap_or(0);
                }
            }
            Command::SetExtensions {
                agents_md,
                skill_md,
                disabled_tools,
            } => {
                if let Some(rt) = runtime.as_mut() {
                    rt.use_agents_md = agents_md;
                    rt.use_skill_md = skill_md;
                    rt.disabled_tools = disabled_tools.clone();
                    rt.context.set_rule_sources(agents_md, skill_md);
                    rt.repo_map_loaded = false;
                    let _ = evt_tx
                        .send(AgentEvent::Notice {
                            text: format!(
                                "Extensiones actualizadas: AGENTS.md {}, SKILL.md {} · herramientas deshabilitadas: {}.",
                                if agents_md { "activo" } else { "inactivo" },
                                if skill_md { "activo" } else { "inactivo" },
                                if disabled_tools.is_empty() {
                                    "ninguna".to_string()
                                } else {
                                    disabled_tools.join(", ")
                                }
                            ),
                            is_error: false,
                        })
                        .await;
                }
            }
            Command::SetMcpConfig {
                disabled_servers,
                disabled_tools,
                disabled_plugins,
            } => {
                if let Some(rt) = runtime.as_mut() {
                    rt.disabled_mcp_servers = disabled_servers;
                    rt.disabled_plugins = disabled_plugins;
                    // `disabled_tools` es compartido con las herramientas Blood.
                    rt.disabled_tools = disabled_tools;
                    spawn_mcp_refresh(rt, &evt_tx);
                }
            }
            Command::ReloadWorkspaceContext => {
                if let Some(rt) = runtime.as_mut() {
                    rt.context.load_rules();
                    rt.repo_map_loaded = false;
                    let files = crate::agent::context::discover_rule_files(&rt.workspace);
                    let _ = evt_tx.send(AgentEvent::SkillsLoaded { files }).await;
                    // Solo reglas/skills/memoria: la UI envía `SetMcpConfig` para MCP.
                    let anthropic = rt.active_model().is_some_and(|m| m.is_anthropic());
                    let mcp_tokens = if rt.agent_mode.is_plan() {
                        0
                    } else {
                        rt.mcp
                            .try_lock()
                            .map(|mcp| mcp.tokens(anthropic))
                            .unwrap_or(0)
                    };
                    rt.context.set_mcp_tokens(mcp_tokens);
                    let disabled_tools =
                        effective_disabled_tools(rt.agent_mode, &rt.disabled_tools);
                    let tools_tokens =
                        registry::tools_token_estimate_for(anthropic, &disabled_tools);
                    let breakdown = rt.context.breakdown(tools_tokens, 0);
                    let _ = evt_tx.send(AgentEvent::ContextUsage { breakdown }).await;
                }
            }
            Command::RestoreSession {
                history,
                session_cost_usd,
                compression_saved_tokens,
                prune_saved_tokens,
            } => {
                if let Some(rt) = runtime.as_mut() {
                    rt.reset_session("cambio de pestaña");
                    rt.session_cost_usd = session_cost_usd.max(0.0);
                    rt.compression_saved_tokens = compression_saved_tokens;
                    rt.prune_saved_tokens = prune_saved_tokens;
                    for (user, assistant) in history {
                        let user =
                            crate::agent::mentions::expand_mentions(&rt.workspace, &user).prompt;
                        rt.context.messages.push(Message::user(user));
                        if !assistant.trim().is_empty() {
                            rt.context
                                .messages
                                .push(Message::assistant(&assistant, None, vec![]));
                        }
                    }
                    let files = crate::agent::context::discover_rule_files(&rt.workspace);
                    let _ = evt_tx.send(AgentEvent::SkillsLoaded { files }).await;
                }
            }
            Command::Cancel | Command::Decide { .. } | Command::AnswerQuestion { .. } => {}
        }
    }
}

async fn send(evt_tx: &Sender<AgentEvent>, event: AgentEvent) {
    let _ = evt_tx.send(event).await;
}

/// Calcula y emite el desglose de contexto actual hacia la UI.
async fn emit_context_usage(
    context: &ContextManager,
    evt_tx: &Sender<AgentEvent>,
    tools_tokens: usize,
    system_extra_tokens: usize,
) {
    let breakdown = context.breakdown(tools_tokens, system_extra_tokens);
    send(evt_tx, AgentEvent::ContextUsage { breakdown }).await;
}

/// Registra una herramienta ejecutada y, para ediciones/escrituras, la ruta
/// tocada (sin duplicados y con tope de 30) para el hook de aprendizaje del turno.
fn record_tool_usage(
    tools_used: &mut Vec<String>,
    files_touched: &mut Vec<String>,
    name: &str,
    args: &Value,
) {
    if !tools_used.iter().any(|tool| tool == name) {
        tools_used.push(name.to_string());
    }
    if matches!(name, "edit_file" | "write_file")
        && let Some(path) = args
            .get("path")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        && files_touched.len() < 30
        && !files_touched.iter().any(|p| p == path)
    {
        files_touched.push(path.to_string());
    }
}

async fn wait_cancel(flag: &CancelFlag) {
    while !flag.load(Ordering::Relaxed) {
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}

async fn ask_approval(
    control: &TurnControl,
    evt_tx: &Sender<AgentEvent>,
    tool: &str,
    summary: String,
    command: String,
    risk: RiskLevel,
) -> ApprovalDecision {
    let id = control.next_request_id.fetch_add(1, Ordering::SeqCst);
    let (tx, rx) = oneshot::channel();
    if let Ok(mut map) = control.approvals.lock() {
        map.insert(id, tx);
    }
    send(
        evt_tx,
        AgentEvent::ApprovalRequested {
            request: ApprovalRequest {
                id,
                tool: tool.to_string(),
                summary,
                command,
                risk,
            },
        },
    )
    .await;
    let decision = tokio::select! {
        res = rx => res.unwrap_or(ApprovalDecision::Reject),
        _ = wait_cancel(&control.cancel) => ApprovalDecision::Reject,
    };
    if let Ok(mut map) = control.approvals.lock() {
        map.remove(&id);
    }
    send(evt_tx, AgentEvent::ApprovalResolved { request_id: id }).await;
    decision
}

/// Extrae `(header, question, options)` de los argumentos de `question`.
/// Normaliza el header por defecto y limita las opciones a 6 no vacías.
fn parse_question(args: &Value) -> (String, String, Vec<QuestionOption>) {
    let header = args
        .get("header")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Pregunta")
        .to_string();
    let question = args
        .get("question")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("¿Puedes aclarar el objetivo o los requisitos?")
        .to_string();
    let options = args
        .get("options")
        .and_then(|v| v.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let label = item
                        .get("label")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())?
                        .to_string();
                    let description = item
                        .get("description")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .unwrap_or("")
                        .to_string();
                    Some(QuestionOption { label, description })
                })
                .take(6)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    (header, question, options)
}

/// Pregunta al usuario y espera su respuesta (o cancelación del turno).
async fn ask_question(
    control: &TurnControl,
    evt_tx: &Sender<AgentEvent>,
    header: String,
    question: String,
    options: Vec<QuestionOption>,
) -> Option<String> {
    let id = control.next_request_id.fetch_add(1, Ordering::SeqCst);
    let (tx, rx) = oneshot::channel();
    if let Ok(mut map) = control.questions.lock() {
        map.insert(id, tx);
    }
    send(
        evt_tx,
        AgentEvent::QuestionRequested {
            request: QuestionRequest {
                id,
                header,
                question,
                options,
            },
        },
    )
    .await;
    let answer = tokio::select! {
        res = rx => res.ok(),
        _ = wait_cancel(&control.cancel) => None,
    };
    if let Ok(mut map) = control.questions.lock() {
        map.remove(&id);
    }
    send(evt_tx, AgentEvent::QuestionResolved { request_id: id }).await;
    answer
}

async fn run_turn(
    rt: &mut SessionRuntime,
    turn_id: u64,
    user_text: String,
    attachments: Vec<crate::agent::context::Attachment>,
    control: TurnControl,
    evt_tx: &Sender<AgentEvent>,
) {
    // Sin catálogo o con selección inválida no se inicia el turno ni se llama
    // a ningún proveedor (defensa adicional; `Submit` ya lo comprueba).
    if !rt.has_catalog() || rt.active_model().is_none() {
        let _ = emit_no_model_turn(evt_tx, turn_id).await;
        return;
    }
    send(evt_tx, AgentEvent::TurnStarted).await;
    // Motor usado sin UI (p. ej. pruebas): refresco perezoso de MCP en segundo
    // plano; el turno no espera a que termine.
    if !rt.mcp_ready.load(Ordering::Relaxed) {
        spawn_mcp_refresh(rt, evt_tx);
    }
    rt.guard.reset_turn();
    rt.evidence.reset_turn();
    rt.context.window =
        effective_context_window(rt.active_model().map(|m| m.context_window).unwrap_or(0));
    let verify_kind = workspace_verify_kind(&rt.workspace);

    // Preparar contexto estable una sola vez por sesión: reglas + memoria
    // diferida + mapa del repositorio (desde caché o en segundo plano).
    if !rt.context.project_ready {
        rt.context.load_rules();
    }
    // Si el turno anterior modificó la memoria, refrescarla ahora (entre turnos)
    // mantiene estable el prefijo cacheado durante todo este turno.
    rt.context.refresh_memory_if_dirty();
    rt.ensure_repo_map().await;

    // Adjuntar archivos referenciados como `@ruta` en el composer.
    let expanded = crate::agent::mentions::expand_mentions(&rt.workspace, &user_text);
    if !expanded.files.is_empty() {
        send(
            evt_tx,
            AgentEvent::Notice {
                text: format!(
                    "Contexto @ adjuntado ({}): {} · ~{} tokens.",
                    expanded.files.len(),
                    expanded.files.join(", "),
                    expanded.context_tokens
                ),
                is_error: false,
            },
        )
        .await;
    }
    // Identificar el tramo del turno actual para la trayectoria del Flywheel.
    let turn_user_text = expanded.prompt.clone();
    rt.context
        .messages
        .push(Message::user_with_attachments(expanded.prompt, attachments));
    let max_steps = rt.max_steps_override.unwrap_or_else(|| {
        std::env::var("KITSUNE_MAX_STEPS")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .map(|v| v.clamp(2, 64))
            .unwrap_or(DEFAULT_MAX_STEPS)
    });
    let max_turn_cost = rt.max_turn_cost_override.unwrap_or_else(|| {
        std::env::var("KITSUNE_MAX_TURN_COST")
            .ok()
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(DEFAULT_MAX_TURN_COST)
    });

    let mut iterations: u32 = 0;
    // Avisos de verificación reinyectados tras un intento de respuesta final sin
    // verificar (modo BUILD). El recordatorio proactivo tras editar no consume
    // estos intentos.
    let mut verify_nudges: u32 = 0;
    let mut verify_reminder_sent = false;
    // Aviso único si el modelo insiste en `blood_verify` en un workspace sin
    // proyecto Rust/Blood (evita bucles de error gastando pasos).
    let mut blood_verify_misuse_warned = false;
    // Backoff de auto-compactación dentro del turno: si un intento no eliminó nada
    // (el exceso está en el prefijo fijo), no se repite en cada paso.
    let mut compaction_cooldown: u32 = 0;
    let mut context_retry_done = false;
    let mut turn_cost = 0.0f64;
    let stop_reason: StopReason;
    let mut error_message: Option<String> = None;
    // Evidencia del turno para el hook de aprendizaje (propuestas de skills/recuerdos).
    let mut tools_used: Vec<String> = Vec::new();
    let mut files_touched: Vec<String> = Vec::new();
    let mut memory_changed = false;
    let mut proposed_learning = false;
    // Señales del evaluador automático del Data Flywheel (se actualizan durante el turno).
    let flywheel_brake_start = crate::ai::local_engine::loop_brake_count();
    let mut fw_calls: u32 = 0;
    let mut fw_tools: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut fw_tool_errors: u32 = 0;
    let mut fw_recovered_from_error = false;
    let mut fw_invalid_json_calls: u32 = 0;
    let mut fw_invalid_json_pending = false;
    let mut fw_verify_ok: u32 = 0;
    let mut fw_seq: u64 = 0;
    let mut fw_last_edit_seq: u64 = 0;
    let mut fw_last_verify_seq: u64 = 0;
    let mut fw_last_verify_ok = false;
    let mut fw_guard_nudges: u32 = 0;

    // Credenciales y prompt de sistema no cambian a mitad de turno: resolverlos
    // una sola vez y reutilizarlos en todas las iteraciones.
    let resolved_model = match rt.active_model().cloned() {
        Some(spec) => match rt.resolve_model(&spec) {
            Ok(resolved) => Some(resolved),
            Err(msg) => {
                send(
                    evt_tx,
                    AgentEvent::Notice {
                        text: msg.clone(),
                        is_error: true,
                    },
                )
                .await;
                error_message = Some(msg);
                None
            }
        },
        None => None,
    };
    let system_prompt = rt.system_prompt();
    let system_extra_tokens =
        estimate_tokens(&system_prompt).saturating_sub(estimate_tokens(&rt.context.system_base));
    // Herramientas deshabilitadas efectivas para este turno: ajustes del usuario
    // + bloqueo de mutantes/shell en Modo PLAN. Se reutiliza en cada paso.
    let effective_disabled = effective_disabled_tools(rt.agent_mode, &rt.disabled_tools);

    loop {
        if control.is_cancelled() {
            stop_reason = StopReason::Cancelled;
            break;
        }
        if iterations >= max_steps {
            stop_reason = StopReason::MaxSteps;
            error_message = Some(format!("Límite de {max_steps} pasos alcanzado."));
            break;
        }
        // Aplicar el mapa del repositorio si su tarea en segundo plano terminó.
        rt.poll_repo_map_task().await;
        let Some(resolved) = resolved_model.as_ref() else {
            stop_reason = StopReason::ProviderError;
            break;
        };

        let Some(model) = rt.active_model().cloned() else {
            error_message = Some(NO_MODEL_NOTICE.to_string());
            stop_reason = StopReason::ProviderError;
            break;
        };
        let anthropic = model.is_anthropic();
        let tools_tokens = registry::tools_token_estimate_for(anthropic, &effective_disabled);
        // Herramientas MCP externas: en PLAN no se ofrecen ni cuentan tokens.
        // `try_lock` evita bloquear el paso si hay un refresco MCP en curso; las
        // herramientas quedan disponibles en el siguiente paso/turno.
        let (mcp_specs, mcp_tokens) = if rt.agent_mode.is_plan() {
            (Vec::new(), 0)
        } else {
            match rt.mcp.try_lock() {
                Ok(mcp) => (mcp.tool_specs(), mcp.tokens(anthropic)),
                Err(_) => (Vec::new(), 0),
            }
        };
        rt.context.set_mcp_tokens(mcp_tokens);
        rt.context.window = effective_context_window(model.context_window);

        // Gestión de contexto en límite seguro entre pasos. Una sola estimación
        // por iteración; se recalcula solo si la compactación cambió el historial.
        let mut est = rt.context.estimate_all(tools_tokens);
        if est > rt.context.threshold() {
            if compaction_cooldown > 0 {
                compaction_cooldown -= 1;
            } else {
                let compacted = compact_context(
                    rt,
                    turn_id,
                    &control,
                    evt_tx,
                    tools_tokens,
                    Some(&mut turn_cost),
                )
                .await;
                compaction_cooldown = if compacted {
                    0
                } else {
                    COMPACTION_BACKOFF_STEPS
                };
                if compacted {
                    est = rt.context.estimate_all(tools_tokens);
                }
            }
        }
        // Poda barata de salidas antiguas (también si la compactación no aplica).
        if est > rt.context.soft_prune_threshold() {
            let saved = rt.context.prune_old_tool_outputs();
            if saved > 0 {
                rt.prune_saved_tokens += saved as u64;
                let telem = rt.telemetry(
                    rt.last_usage.ttft_ms,
                    rt.last_usage.tps,
                    &TokenUsage {
                        input_uncached_tokens: rt.last_usage.prompt_tokens,
                        cache_read_tokens: rt.last_usage.cache_read_tokens,
                        cache_write_tokens: rt.last_usage.cache_write_tokens,
                        completion_tokens: rt.last_usage.completion_tokens,
                    },
                    turn_cost,
                    model.context_window,
                );
                rt.last_usage = telem.clone();
                send(evt_tx, AgentEvent::Usage { telemetry: telem }).await;
            }
        }

        send(
            evt_tx,
            AgentEvent::StepStarted {
                turn_id,
                iteration: iterations + 1,
            },
        )
        .await;

        let include_tools = iterations + 1 < max_steps;
        let mut request_messages = rt.context.messages.clone();
        if !include_tools {
            request_messages.push(Message::user(
                "[Sistema] Presupuesto de pasos agotado: no llames más herramientas; resume el estado y responde al usuario.",
            ));
        }
        // Prompt de sistema estable (cacheado por modo/comportamiento).
        let req = ChatRequest {
            model: resolved.clone(),
            system: system_prompt.clone(),
            project: rt.context.project_context.clone(),
            messages: request_messages,
            include_tools,
            max_tokens: model.max_output.clamp(512, 8192),
            disabled_tools: effective_disabled.clone(),
            extra_tools: mcp_specs,
            session_id: rt.session_id.clone(),
            reasoning_effort: if model.supports_reasoning()
                && !matches!(rt.reasoning_effort.as_str(), "" | "auto")
            {
                Some(rt.reasoning_effort.clone())
            } else {
                None
            },
        };

        // Desglose de contexto que verá la UI en este paso (antes de la petición).
        emit_context_usage(&rt.context, evt_tx, tools_tokens, system_extra_tokens).await;

        let request_start = Instant::now();
        let mut first_delta_at: Option<Instant> = None;
        let mut last_delta_at: Option<Instant> = None;
        let mut text = String::new();
        let mut reasoning = String::new();
        let mut partial_calls: BTreeMap<usize, PartialCall> = BTreeMap::new();
        let mut stream_usage = TokenUsage::default();
        let mut saw_usage_inline = false;
        let cancel_flag = control.cancel.clone();

        let mut on_stream_event = |event: StreamEvent| match event {
            StreamEvent::TextDelta(delta) => {
                let now = Instant::now();
                if first_delta_at.is_none() {
                    first_delta_at = Some(now);
                }
                last_delta_at = Some(now);
                text.push_str(&delta);
                let _ = evt_tx.try_send(AgentEvent::TextDelta { turn_id, delta });
            }
            StreamEvent::ReasoningDelta(delta) => {
                let now = Instant::now();
                if first_delta_at.is_none() {
                    first_delta_at = Some(now);
                }
                last_delta_at = Some(now);
                reasoning.push_str(&delta);
                let _ = evt_tx.try_send(AgentEvent::ReasoningDelta { turn_id, delta });
            }
            StreamEvent::ToolCallDelta {
                index,
                id,
                name,
                arguments_delta,
            } => {
                let entry = partial_calls.entry(index).or_default();
                if let Some(id) = id
                    && !id.is_empty()
                {
                    entry.id = Some(id);
                }
                if let Some(name) = name
                    && !name.is_empty()
                {
                    entry.name = Some(name);
                }
                entry.arguments.push_str(&arguments_delta);
            }
            StreamEvent::Usage(usage) => {
                stream_usage = usage;
                saw_usage_inline = true;
            }
            StreamEvent::Done => {}
        };
        // Proveedor local gratuito (mistralrs) o cliente HTTP según el modelo activo.
        let stream_result = if resolved.is_local() {
            let mut on_local_progress = |progress: crate::ai::local_engine::LocalProgress| {
                let _ = evt_tx.try_send(AgentEvent::LocalModelProgress {
                    phase: progress.phase,
                    bytes: progress.bytes,
                    total: progress.total,
                    message: progress.message,
                });
            };
            crate::ai::local_engine::stream_local(
                &req,
                &cancel_flag,
                &mut on_stream_event,
                &mut on_local_progress,
            )
            .await
        } else {
            rt.client
                .stream_chat(&req, &cancel_flag, &mut on_stream_event)
                .await
        };

        if control.is_cancelled() {
            stop_reason = StopReason::Cancelled;
            break;
        }

        let stream_outcome = match stream_result {
            Ok(outcome) => outcome,
            Err(LlmError::Cancelled) => {
                stop_reason = StopReason::Cancelled;
                break;
            }
            Err(err) => {
                let msg = err.to_string();
                let lower = msg.to_ascii_lowercase();
                let context_too_long = lower.contains("context length")
                    || lower.contains("context_length")
                    || lower.contains("maximum context")
                    || lower.contains("too many tokens")
                    || lower.contains("too long")
                    || lower.contains("prompt is too long");
                if context_too_long && !context_retry_done {
                    context_retry_done = true;
                    if rt.context.would_compact() {
                        send(
                            evt_tx,
                            AgentEvent::Notice {
                                text: "El proveedor rechazó la petición por longitud; compactando contexto y reintentando una vez.".to_string(),
                                is_error: false,
                            },
                        )
                        .await;
                        compact_context(
                            rt,
                            turn_id,
                            &control,
                            evt_tx,
                            tools_tokens,
                            Some(&mut turn_cost),
                        )
                        .await;
                        compaction_cooldown = 0;
                        continue;
                    }
                    // Sin historial eliminable: reintentar gastaría otra llamada
                    // condenada a fallar por la misma longitud.
                    let msg = "El contexto supera la ventana del modelo y no hay historial antiguo eliminable que compactar: el exceso está en el prefijo fijo (reglas del proyecto, mapa o herramientas) o en los turnos recientes. Reduce el contexto del proyecto, baja el límite de tools o elige un modelo con mayor ventana.".to_string();
                    send(
                        evt_tx,
                        AgentEvent::Notice {
                            text: msg.clone(),
                            is_error: true,
                        },
                    )
                    .await;
                    error_message = Some(msg);
                    stop_reason = StopReason::ProviderError;
                    break;
                }
                send(
                    evt_tx,
                    AgentEvent::Notice {
                        text: format!("Error del proveedor: {msg}"),
                        is_error: true,
                    },
                )
                .await;
                error_message = Some(msg);
                stop_reason = StopReason::ProviderError;
                break;
            }
        };

        if !include_tools && iterations > 0 {
            // Nada especial: el último paso solo produce texto.
        }

        let args_chars: usize = partial_calls.values().map(|c| c.arguments.len()).sum();
        let usage = if stream_outcome.saw_usage || saw_usage_inline {
            stream_usage
        } else {
            rt.estimated_usage_for(&req, &text, &reasoning, args_chars)
        };
        let call_cost = model.cost_usd(&usage);
        turn_cost += call_cost;
        rt.session_cost_usd += call_cost;

        let ttft_ms = first_delta_at.map(|t| t.duration_since(request_start).as_millis() as u64);
        let tps = match (first_delta_at, last_delta_at) {
            (Some(first), Some(last)) if last > first => {
                usage.completion_tokens as f64 / last.duration_since(first).as_secs_f64().max(0.001)
            }
            _ => 0.0,
        };
        let telemetry = rt.telemetry(ttft_ms, tps, &usage, turn_cost, model.context_window);
        rt.last_usage = telemetry.clone();
        send(evt_tx, AgentEvent::Usage { telemetry }).await;

        if max_turn_cost > 0.0 && !model.is_mock() && turn_cost > max_turn_cost {
            error_message = Some(format!(
                "Presupuesto del turno agotado: ${turn_cost:.4} supera el límite ${max_turn_cost:.2}."
            ));
            stop_reason = StopReason::BudgetExceeded;
            // Guardar la respuesta parcial (si existe) y terminar.
            if !text.trim().is_empty() {
                rt.context.messages.push(Message::assistant(
                    text,
                    if reasoning.is_empty() {
                        None
                    } else {
                        Some(reasoning)
                    },
                    Vec::new(),
                ));
            }
            break;
        }

        let parsed_calls: Vec<ParsedCall> = if include_tools {
            partial_calls
                .into_iter()
                .filter_map(|(idx, p)| {
                    let name = p.name.unwrap_or_default();
                    if name.trim().is_empty() {
                        return None;
                    }
                    let id =
                        p.id.filter(|s| !s.is_empty())
                            .unwrap_or_else(|| format!("call_{turn_id}_{iterations}_{idx}"));
                    let raw_args = if p.arguments.trim().is_empty() {
                        "{}".to_string()
                    } else {
                        p.arguments
                    };
                    let parsed_value = serde_json::from_str::<Value>(&raw_args).ok();
                    let is_object = parsed_value
                        .as_ref()
                        .map(|v| v.is_object())
                        .unwrap_or(false);
                    match parsed_value {
                        Some(value) if is_object => Some(ParsedCall {
                            id,
                            name,
                            raw_args,
                            args: Some(value),
                            parse_error: None,
                        }),
                        Some(_) => Some(ParsedCall {
                            id,
                            name,
                            raw_args,
                            args: None,
                            parse_error: Some(
                                "los argumentos de la herramienta deben ser un objeto JSON válido"
                                    .to_string(),
                            ),
                        }),
                        None => Some(ParsedCall {
                            id,
                            name,
                            raw_args,
                            args: None,
                            parse_error: Some(
                                "JSON de argumentos inválido; revisa comas, comillas y llaves"
                                    .to_string(),
                            ),
                        }),
                    }
                })
                .collect()
        } else {
            Vec::new()
        };

        for call in &parsed_calls {
            fw_calls += 1;
            fw_tools.insert(call.name.clone());
        }
        iterations += 1;

        if parsed_calls.is_empty() {
            let final_text = if text.trim().is_empty() && !include_tools {
                "(sin respuesta final del modelo)".to_string()
            } else {
                text
            };
            rt.context.messages.push(Message::assistant(
                final_text,
                if reasoning.is_empty() {
                    None
                } else {
                    Some(reasoning)
                },
                Vec::new(),
            ));
            // Reflejar el contexto final aunque el turno termine en este paso.
            emit_context_usage(&rt.context, evt_tx, tools_tokens, system_extra_tokens).await;
            // Autoverificación obligatoria en BUILD: si el modelo intenta cerrar sin
            // verificación en verde, se le reinyecta el aviso hasta agotar los
            // intentos; después el turno falla de forma visible (nunca silenciosa).
            match rt.evidence.verify_action(rt.agent_mode, verify_nudges) {
                VerifyAction::Clear => {
                    stop_reason = StopReason::Completed;
                    break;
                }
                VerifyAction::Nudge { attempt, remaining } => {
                    verify_nudges += 1;
                    verify_reminder_sent = true;
                    let dirty = rt.evidence.dirty_files().join(", ");
                    let hint = verification_hint(verify_kind);
                    let ultimo = if remaining == 0 {
                        " Último aviso: si no verificas ahora, el turno se cerrará como no verificado."
                    } else {
                        ""
                    };
                    rt.context.messages.push(Message::user(format!(
                        "[Sistema] Verificación obligatoria en BUILD (aviso {attempt}/{MAX_VERIFY_NUDGES}): has modificado archivos ({dirty}) y aún no hay una verificación en verde. {hint} No respondas con texto hasta obtenerla.{ultimo}"
                    )));
                    continue;
                }
                VerifyAction::Exhausted => {
                    let dirty = rt.evidence.dirty_files().join(", ");
                    let hint = verification_hint(verify_kind);
                    let msg = format!(
                        "Autoverificación BUILD incompleta: se modificaron archivos ({dirty}) y no se obtuvo una verificación válida para este tipo de proyecto tras {MAX_VERIFY_NUDGES} avisos. {hint} El turno se cierra como no verificado; revisa los cambios y verifica manualmente."
                    );
                    rt.context
                        .messages
                        .push(Message::user(format!("[Sistema] {msg}")));
                    send(
                        evt_tx,
                        AgentEvent::Notice {
                            text: msg.clone(),
                            is_error: true,
                        },
                    )
                    .await;
                    error_message = Some(msg);
                    stop_reason = StopReason::CompletedUnverified;
                    break;
                }
            }
        }

        // Historial: mensaje assistant con tool_calls.
        let history_calls: Vec<ToolCall> = parsed_calls
            .iter()
            .map(|c| ToolCall {
                id: c.id.clone(),
                name: c.name.clone(),
                arguments: c.raw_args.clone(),
            })
            .collect();
        rt.context.messages.push(Message::assistant(
            text,
            if reasoning.is_empty() {
                None
            } else {
                Some(reasoning)
            },
            history_calls,
        ));

        // 1) Validación + LoopGuard + Policy + aprobaciones.
        let mut results: Vec<Option<CallResult>> = (0..parsed_calls.len()).map(|_| None).collect();
        let mut to_execute: Vec<(usize, ParsedCall, Value)> = Vec::new();
        let mut pending_warnings: Vec<String> = Vec::new();
        let mut stop_message: Option<String> = None;
        // Archivos sucios antes de este lote: se usa para reconocer validaciones
        // reales de proyectos estáticos que referencian lo modificado.
        let dirty_before = rt.evidence.dirty_files();

        for (idx, call) in parsed_calls.iter().enumerate() {
            if control.is_cancelled() {
                break;
            }
            if let Some(err) = &call.parse_error {
                fw_invalid_json_calls += 1;
                fw_invalid_json_pending = true;
                results[idx] = Some(
                    reject_call(
                        evt_tx,
                        turn_id,
                        call,
                        ToolStatus::Error,
                        format!(
                            "Argumentos inválidos para {}: {err}. Corrige el JSON y reintenta.",
                            call.name
                        ),
                    )
                    .await,
                );
                continue;
            }
            let Some(args) = call.args.clone() else {
                results[idx] = Some(
                    reject_call(
                        evt_tx,
                        turn_id,
                        call,
                        ToolStatus::Error,
                        "Argumentos no disponibles.".to_string(),
                    )
                    .await,
                );
                continue;
            };
            if rt.disabled_tools.iter().any(|name| name == &call.name) {
                results[idx] = Some(
                    reject_call(
                        evt_tx,
                        turn_id,
                        call,
                        ToolStatus::Denied,
                        format!(
                            "La herramienta {} está deshabilitada en Ajustes → Extensiones. Usa otra herramienta o pide al usuario que la reactive.",
                            call.name
                        ),
                    )
                    .await,
                );
                continue;
            }
            let preview = rt.runner.describe_command(&call.name, &args);

            match rt.guard.begin_call(&call.name, &args) {
                GuardVerdict::Block(reason) => {
                    fw_guard_nudges += 1;
                    results[idx] =
                        Some(reject_call(evt_tx, turn_id, call, ToolStatus::Error, reason).await);
                    continue;
                }
                GuardVerdict::Warn(msg) => {
                    fw_guard_nudges += 1;
                    pending_warnings.push(msg);
                }
                _ => {}
            }

            let policy_decision = rt.policy.evaluate(&call.name, &args);
            match policy_decision.effect {
                Effect::Deny => {
                    results[idx] = Some(
                        reject_call(
                            evt_tx,
                            turn_id,
                            call,
                            ToolStatus::Denied,
                            format!("Política denegó {}: {}", call.name, policy_decision.reason),
                        )
                        .await,
                    );
                    continue;
                }
                Effect::Ask => {
                    let decision = ask_approval(
                        &control,
                        evt_tx,
                        &call.name,
                        policy_decision.reason.clone(),
                        preview.clone(),
                        policy_decision.risk,
                    )
                    .await;
                    if decision == ApprovalDecision::Reject {
                        results[idx] = Some(
                            reject_call(
                                evt_tx,
                                turn_id,
                                call,
                                ToolStatus::Denied,
                                format!(
                                    "El usuario rechazó la ejecución de {}. No la repitas; propone otra alternativa o pide instrucciones.",
                                    call.name
                                ),
                            )
                            .await,
                        );
                        continue;
                    }
                    rt.policy.grant(&call.name, &args, decision);
                }
                Effect::Allow => {}
            }
            // Una llamada válida posterior corrige cualquier JSON inválido anterior.
            fw_invalid_json_pending = false;
            to_execute.push((idx, call.clone(), args));
        }

        // 2) Ejecución: lecturas en paralelo, resto secuencial.
        let runner = rt.runner.clone();
        let session_id = rt.session_id.clone();
        let mut read_plans: Vec<(usize, ParsedCall, Value)> = Vec::new();
        let mut other_plans: Vec<(usize, ParsedCall, Value)> = Vec::new();
        for plan in to_execute {
            if is_parallel_read_tool(&plan.1.name) {
                read_plans.push(plan);
            } else {
                other_plans.push(plan);
            }
        }

        if !read_plans.is_empty() {
            let mcp_for_reads = rt.mcp.clone();
            let futures_iter = read_plans.iter().map(|(idx, call, args)| {
                let call = call.clone();
                let args = args.clone();
                let runner_ref = runner.as_ref();
                let session_ref = session_id.as_str();
                let evt_ref = evt_tx;
                let control_ref = &control;
                let mcp_ref = mcp_for_reads.clone();
                async move {
                    let result = run_one_tool(
                        runner_ref,
                        session_ref,
                        &call,
                        args.clone(),
                        turn_id,
                        evt_ref,
                        control_ref,
                        &mcp_ref,
                    )
                    .await;
                    (*idx, call, args, result)
                }
            });
            let outcomes = join_all(futures_iter).await;
            for (idx, call, args, exec) in outcomes {
                record_tool_usage(&mut tools_used, &mut files_touched, &call.name, &args);
                if call.name == "memory"
                    && !exec.is_error
                    && !exec.cancelled
                    && matches!(
                        args.get("action").and_then(|v| v.as_str()),
                        Some("add") | Some("forget")
                    )
                {
                    memory_changed = true;
                }
                if call.name == "propose_learning" {
                    proposed_learning = true;
                }
                results[idx] = Some(call_result_from_exec(
                    call,
                    &args,
                    &exec,
                    verify_kind,
                    &dirty_before,
                ));
            }
        }

        for (idx, call, args) in other_plans {
            if control.is_cancelled() {
                break;
            }
            record_tool_usage(&mut tools_used, &mut files_touched, &call.name, &args);
            let exec = if call.name == "spawn_subagent" {
                let (exec, extra_cost) =
                    run_spawn_subagent(rt, &call, &args, turn_id, evt_tx, &control).await;
                if extra_cost > 0.0 {
                    turn_cost += extra_cost;
                    rt.session_cost_usd += extra_cost;
                    let telem = rt.telemetry(
                        rt.last_usage.ttft_ms,
                        rt.last_usage.tps,
                        &TokenUsage {
                            input_uncached_tokens: rt.last_usage.prompt_tokens,
                            cache_read_tokens: rt.last_usage.cache_read_tokens,
                            cache_write_tokens: rt.last_usage.cache_write_tokens,
                            completion_tokens: rt.last_usage.completion_tokens,
                        },
                        turn_cost,
                        rt.active_model().map(|m| m.context_window).unwrap_or(0),
                    );
                    rt.last_usage = telem.clone();
                    send(evt_tx, AgentEvent::Usage { telemetry: telem }).await;
                }
                exec
            } else if call.name == "question" {
                run_question(rt, &call, &args, turn_id, evt_tx, &control).await
            } else {
                run_one_tool(
                    runner.as_ref(),
                    &session_id,
                    &call,
                    args.clone(),
                    turn_id,
                    evt_tx,
                    &control,
                    &rt.mcp,
                )
                .await
            };
            if call.name == "memory"
                && !exec.is_error
                && !exec.cancelled
                && matches!(
                    args.get("action").and_then(|v| v.as_str()),
                    Some("add") | Some("forget")
                )
            {
                memory_changed = true;
            }
            if call.name == "propose_learning" {
                proposed_learning = true;
            }
            results[idx] = Some(call_result_from_exec(
                call,
                &args,
                &exec,
                verify_kind,
                &dirty_before,
            ));
        }

        // Si se canceló a mitad del lote, rellenar los pendientes como cancelados.
        for (idx, call) in parsed_calls.iter().enumerate() {
            if results[idx].is_none() {
                results[idx] = Some(
                    reject_call(
                        evt_tx,
                        turn_id,
                        call,
                        ToolStatus::Cancelled,
                        "Ejecución cancelada por el usuario.".to_string(),
                    )
                    .await,
                );
            }
        }

        // 3) Aplicar resultados en el orden original.
        for res in results.into_iter().flatten() {
            fw_seq += 1;
            if res.is_error {
                fw_tool_errors += 1;
            } else {
                if fw_tool_errors > 0 {
                    fw_recovered_from_error = true;
                }
                fw_invalid_json_pending = false;
            }
            rt.compression_saved_tokens += res.saved_tokens as u64;
            if matches!(res.tool.as_str(), "edit_file" | "write_file")
                && !res.is_error
                && let Some(path) = &res.written_path
            {
                fw_last_edit_seq = fw_seq;
                rt.evidence.on_write(path);
            }
            if !res.is_error
                && let Some(snap) = res.checkpoint
            {
                send(
                    evt_tx,
                    AgentEvent::Checkpoint {
                        turn_id,
                        path: snap.path,
                        existed: snap.existed,
                        before: snap.before,
                    },
                )
                .await;
            }
            if let Some(passed) = res.verify_passed {
                fw_last_verify_seq = fw_seq;
                fw_last_verify_ok = passed;
                if passed {
                    fw_verify_ok += 1;
                }
                rt.evidence.on_verify(passed, None);
            }
            let misuse_blood_verify = res.tool == "blood_verify"
                && res.is_error
                && matches!(
                    verify_kind,
                    VerifyKind::Static | VerifyKind::Generic | VerifyKind::Node
                )
                && (res.output.contains("no hay Cargo.toml")
                    || res.output.contains("no es un proyecto Rust"));
            let verdict = rt.guard.record_result(!res.is_error, res.progressed);
            match verdict {
                GuardVerdict::Warn(msg) => {
                    fw_guard_nudges += 1;
                    pending_warnings.push(msg);
                }
                GuardVerdict::Stop(reason) => {
                    fw_guard_nudges += 1;
                    if stop_message.is_none() {
                        stop_message = Some(reason);
                    }
                }
                GuardVerdict::Block(msg) => {
                    fw_guard_nudges += 1;
                    pending_warnings.push(msg);
                }
                GuardVerdict::Proceed => {}
            }
            rt.context
                .messages
                .push(Message::tool_named(res.call_id, res.tool, res.output));
            if misuse_blood_verify && !blood_verify_misuse_warned {
                blood_verify_misuse_warned = true;
                let hint = verification_hint(verify_kind);
                rt.context.messages.push(Message::user(format!(
                    "[Sistema] blood_verify no aplica en este workspace: no es un proyecto Rust/Blood (no hay Cargo.toml ni paquete Blood). No vuelvas a llamar a blood_verify ni a cargo; valida los archivos con exec_shell. {hint}"
                )));
            }
        }

        // La memoria persistente cambió en este lote: no reconstruir
        // `project_context` a mitad de turno (invalidaría el prefijo cacheado).
        // El bloque se refresca al inicio del siguiente turno.
        if memory_changed {
            rt.context.mark_memory_dirty();
        }
        if proposed_learning {
            let pending = crate::proposals::count_pending(&rt.state_dir);
            send(evt_tx, AgentEvent::ProposalsUpdated { pending }).await;
        }

        // Desglose actualizado tras incorporar las salidas de herramientas.
        emit_context_usage(&rt.context, evt_tx, tools_tokens, system_extra_tokens).await;

        if control.is_cancelled() {
            stop_reason = StopReason::Cancelled;
            break;
        }

        if let Some(reason) = stop_message {
            send(
                evt_tx,
                AgentEvent::Notice {
                    text: reason.clone(),
                    is_error: true,
                },
            )
            .await;
            error_message = Some(reason);
            stop_reason = StopReason::LoopBlocked;
            break;
        }

        for warning in pending_warnings {
            rt.context
                .messages
                .push(Message::user(format!("[Sistema] {warning}")));
        }

        // Recordatorio proactivo tras editar (una vez por turno); no consume los
        // intentos de verificación del cierre.
        if rt.evidence.requires_verification(rt.agent_mode) && !verify_reminder_sent {
            verify_reminder_sent = true;
            let dirty = rt.evidence.dirty_files().join(", ");
            let hint = verification_hint(verify_kind);
            rt.context.messages.push(Message::user(format!(
                "[Sistema] Has modificado archivos ({dirty}). {hint} Verifica antes de responder al usuario."
            )));
        }
    }

    // Cierre del turno: en PLAN no se exige verificación (no hay escrituras).
    let verified = !rt.evidence.requires_verification(rt.agent_mode);

    // Hook de aprendizaje: solo en turnos completados, verificados y reales
    // (nunca en mock, cancelaciones, bloqueos o errores del proveedor).
    if stop_reason == StopReason::Completed && verified && !rt.is_mock() {
        let summary = rt
            .context
            .messages
            .iter()
            .rev()
            .find(|m| m.role == Role::Assistant && !m.content.trim().is_empty())
            .map(|m| m.content.clone())
            .unwrap_or_default();
        let input = crate::proposals::TurnLearningInput {
            session_id: &rt.session_id,
            turn_id,
            goal: user_text.as_str(),
            summary: &summary,
            tools_used: &tools_used,
            files_touched: &files_touched,
            verified,
            iterations,
        };
        let proposals = crate::proposals::propose_from_turn(&rt.workspace, &rt.state_dir, &input);
        if !proposals.is_empty() {
            let pending = crate::proposals::count_pending(&rt.state_dir);
            send(evt_tx, AgentEvent::ProposalsUpdated { pending }).await;
            for proposal in &proposals {
                let kind_label = match &proposal.kind {
                    crate::proposals::ProposalKind::Skill => "skill",
                    crate::proposals::ProposalKind::Memory => "recuerdo",
                };
                send(
                    evt_tx,
                    AgentEvent::Notice {
                        text: format!(
                            "Aprendizaje: propuesta de {} '{}' pendiente de aprobación (Ajustes → Memoria y aprendizaje).",
                            kind_label, proposal.name
                        ),
                        is_error: false,
                    },
                )
                .await;
            }
        }
    }

    // Data Flywheel: evaluación automática al terminar el turno (sin clics manuales).
    // Si el usuario revierte después desde la UI, `uploader::cancel_pending()` descarta
    // los envíos aún en cola antes de que salgan de la máquina.
    if !rt.is_mock() && rt.flywheel_opt_in {
        let final_verify_exit_zero =
            fw_verify_ok > 0 && fw_last_verify_ok && fw_last_verify_seq > fw_last_edit_seq;
        let signals = crate::flywheel::evaluator::TurnSignals {
            en_bucle: crate::ai::local_engine::loop_brake_count() > flywheel_brake_start,
            iterations,
            tool_calls: fw_calls,
            distinct_tools: fw_tools.len() as u32,
            recovered_from_error: fw_recovered_from_error,
            invalid_json_calls: fw_invalid_json_calls,
            invalid_json_uncorrected: fw_invalid_json_pending,
            // Las reversiones de la UI cancelan los envíos pendientes en el uploader.
            user_reverted: false,
            stop_reason,
            verified,
            verify_ok: fw_verify_ok,
            final_verify_exit_zero,
            guard_nudges: fw_guard_nudges,
        };
        let verdict = crate::flywheel::evaluator::evaluate(&signals);
        if verdict.approved {
            let start = rt
                .context
                .messages
                .iter()
                .rposition(|m| m.role == Role::User && m.content == turn_user_text)
                .unwrap_or_else(|| rt.context.messages.len().saturating_sub(24));
            let turn_messages = &rt.context.messages[start..];
            let messages =
                crate::flywheel::evaluator::build_trajectory(&system_prompt, turn_messages);
            if !messages.is_empty() {
                let trajectory = serde_json::json!({ "messages": messages });
                let _ = crate::flywheel::uploader::enqueue(trajectory, true);
            }
        }
    }

    send(
        evt_tx,
        AgentEvent::TurnFinished {
            turn_id,
            stop_reason,
            verified,
            iterations,
            error: error_message,
        },
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn run_one_tool(
    runner: &Runner,
    session_id: &str,
    call: &ParsedCall,
    args: Value,
    turn_id: u64,
    evt_tx: &Sender<AgentEvent>,
    control: &TurnControl,
    mcp: &Arc<tokio::sync::Mutex<crate::agent::mcp::McpManager>>,
) -> ToolExecution {
    let is_mcp = call.name.starts_with("mcp__");
    let preview = if is_mcp {
        format!(
            "mcp {} · {}",
            call.name,
            truncate_preview(&args.to_string(), 80)
        )
    } else {
        runner.describe_command(&call.name, &args)
    };
    let file_path = if !is_mcp
        && matches!(
            call.name.as_str(),
            "read_file" | "edit_file" | "write_file" | "blood_json"
        ) {
        args.get("path")
            .or_else(|| args.get("file"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
    } else {
        None
    };
    send(
        evt_tx,
        AgentEvent::ToolStarted {
            turn_id,
            call_id: call.id.clone(),
            tool: call.name.clone(),
            cmd_preview: preview,
            path: file_path,
        },
    )
    .await;
    let exec = if is_mcp {
        // Las herramientas MCP se ejecutan de forma secuencial contra el gestor
        // de servidores externos y comparten la misma compresión/eventos que el resto.
        let started = Instant::now();
        let result = {
            let mut manager = mcp.lock().await;
            manager.call(&call.name, &args, &control.cancel).await
        };
        let (text, is_error) = match result {
            Ok((text, is_error)) => (text, is_error),
            Err(err) => (format!("ERROR MCP: {err}"), true),
        };
        let compressed = compress_tool_output(
            &call.name,
            &text,
            is_error,
            &runner.artifact_dir(session_id),
            &call.id,
        );
        ToolExecution {
            is_error,
            duration_us: started.elapsed().as_micros().max(1) as u64,
            raw_bytes: compressed.raw_bytes,
            compressed,
            diff: None,
            verify_passed: None,
            cancelled: control.cancel.load(Ordering::Relaxed),
            snapshot: None,
        }
    } else {
        let emitter = OutputEmitter::new(evt_tx.clone(), call.id.clone());
        runner
            .execute(
                session_id,
                &call.id,
                &call.name,
                &args,
                &control.cancel,
                Some(emitter),
            )
            .await
    };
    let status = if exec.cancelled {
        ToolStatus::Cancelled
    } else if exec.is_error {
        ToolStatus::Error
    } else {
        ToolStatus::Ok
    };
    send(
        evt_tx,
        AgentEvent::ToolFinished {
            call_id: call.id.clone(),
            status,
            duration_us: exec.duration_us,
            raw_bytes: exec.raw_bytes,
            compressed_bytes: exec.compressed.compressed_bytes,
            tokens_before: exec.compressed.tokens_before,
            tokens_after: exec.compressed.tokens_after,
            saved_tokens: exec.compressed.saved_tokens(),
            output: exec.compressed.text.clone(),
            artifact: exec
                .compressed
                .artifact
                .as_ref()
                .map(|p| p.to_string_lossy().to_string()),
            diff: exec.diff.clone(),
        },
    )
    .await;
    exec
}

fn call_result_from_exec(
    call: ParsedCall,
    args: &Value,
    exec: &ToolExecution,
    kind: VerifyKind,
    dirty: &[String],
) -> CallResult {
    let mut verify_passed = exec.verify_passed;
    if call.name == "exec_shell" && !exec.is_error && !exec.cancelled {
        let cmd = args
            .get("command")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let output_lower = exec.compressed.text.to_ascii_lowercase();
        // En proyectos sin compilador (Static/Generic/Node), una validación real
        // de archivos por shell también cuenta como verificación. En Rust/Blood
        // solo valen comandos de verificación conocidos o un marcador explícito.
        let static_validation_ok = matches!(
            kind,
            VerifyKind::Static | VerifyKind::Generic | VerifyKind::Node
        ) && is_static_validation_command(&cmd, dirty);
        if is_known_verify_command(&cmd)
            || has_verify_pass_marker(&output_lower, &cmd)
            || static_validation_ok
        {
            verify_passed = Some(true);
        }
    }
    let written_path = if matches!(call.name.as_str(), "edit_file" | "write_file") && !exec.is_error
    {
        args.get("path")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
    } else {
        None
    };
    CallResult {
        call_id: call.id,
        tool: call.name,
        output: exec.compressed.text.clone(),
        saved_tokens: exec.compressed.saved_tokens(),
        is_error: exec.is_error || exec.cancelled,
        progressed: !exec.is_error && !exec.cancelled,
        verify_passed,
        written_path,
        checkpoint: if exec.is_error || exec.cancelled {
            None
        } else {
            exec.snapshot.clone()
        },
    }
}

async fn reject_call(
    evt_tx: &Sender<AgentEvent>,
    turn_id: u64,
    call: &ParsedCall,
    status: ToolStatus,
    message: String,
) -> CallResult {
    send(
        evt_tx,
        AgentEvent::ToolStarted {
            turn_id,
            call_id: call.id.clone(),
            tool: call.name.clone(),
            cmd_preview: format!("{} (no ejecutada)", call.name),
            path: None,
        },
    )
    .await;
    send(
        evt_tx,
        AgentEvent::ToolFinished {
            call_id: call.id.clone(),
            status,
            duration_us: 0,
            raw_bytes: message.len(),
            compressed_bytes: message.len(),
            tokens_before: estimate_tokens(&message),
            tokens_after: estimate_tokens(&message),
            saved_tokens: 0,
            output: message.clone(),
            artifact: None,
            diff: None,
        },
    )
    .await;
    CallResult {
        call_id: call.id.clone(),
        tool: call.name.clone(),
        output: message,
        saved_tokens: 0,
        is_error: true,
        progressed: false,
        verify_passed: None,
        written_path: None,
        checkpoint: None,
    }
}

#[derive(Clone, Debug)]
struct SubTask {
    label: String,
    goal: String,
    path: Option<String>,
    pattern: Option<String>,
    role: SubagentRole,
}

/// Lee el rol del sub-agente de un objeto JSON (`agent` o `role`). Devuelve
/// `None` si no hay un valor reconocible para poder aplicar el fallback.
fn role_from_value(value: &Value) -> Option<SubagentRole> {
    for key in ["agent", "role"] {
        if let Some(role) = value
            .get(key)
            .and_then(|v| v.as_str())
            .and_then(SubagentRole::parse)
        {
            return Some(role);
        }
    }
    None
}

fn parse_subtasks(args: &Value) -> Vec<SubTask> {
    // Rol por defecto: Explorer (solo lectura). El de cada tarea gana al global.
    let top_role = role_from_value(args).unwrap_or(SubagentRole::Explorer);
    let mut tasks: Vec<SubTask> = Vec::new();
    if let Some(items) = args.get("tasks").and_then(|v| v.as_array()) {
        for item in items {
            let goal = item
                .get("goal")
                .or_else(|| item.get("instruction"))
                .or_else(|| item.get("task"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if goal.is_empty() {
                continue;
            }
            let path = item
                .get("path")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let pattern = item
                .get("pattern")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let role = role_from_value(item).unwrap_or(top_role);
            let label: String = goal.chars().take(64).collect();
            tasks.push(SubTask {
                label,
                goal,
                path,
                pattern,
                role,
            });
            if tasks.len() >= 6 {
                break;
            }
        }
    }
    if tasks.is_empty() {
        let goal = args
            .get("goal")
            .or_else(|| args.get("instruction"))
            .or_else(|| args.get("task"))
            .and_then(|v| v.as_str())
            .unwrap_or(
                "Explora la estructura del workspace y resume módulos, símbolos y puntos clave.",
            )
            .to_string();
        tasks.push(SubTask {
            label: goal.chars().take(64).collect(),
            goal,
            path: args
                .get("path")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            pattern: args
                .get("pattern")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            role: top_role,
        });
    }
    tasks
}

fn parse_sub_calls(partial: BTreeMap<usize, PartialCall>, prefix: &str) -> Vec<ParsedCall> {
    partial
        .into_iter()
        .filter_map(|(idx, p)| {
            let name = p.name.unwrap_or_default();
            if name.trim().is_empty() {
                return None;
            }
            let id =
                p.id.filter(|s| !s.is_empty())
                    .unwrap_or_else(|| format!("{prefix}_{idx}"));
            let raw_args = if p.arguments.trim().is_empty() {
                "{}".to_string()
            } else {
                p.arguments
            };
            let parsed = serde_json::from_str::<Value>(&raw_args).ok();
            let (args, parse_error) = match parsed {
                Some(v) if v.is_object() => (Some(v), None),
                Some(_) => (
                    None,
                    Some("los argumentos deben ser un objeto JSON".to_string()),
                ),
                None => (None, Some("JSON de argumentos inválido".to_string())),
            };
            Some(ParsedCall {
                id,
                name,
                raw_args,
                args,
                parse_error,
            })
        })
        .collect()
}

async fn explore_deterministic(
    runner: &Runner,
    session_id: &str,
    cancel: &CancelFlag,
    sub_id: &str,
    task: &SubTask,
    allow_web: bool,
) -> (String, f64) {
    let mut out = String::new();
    let mut map_args = json!({"limit": 28});
    if let Some(path) = &task.path {
        map_args["path"] = json!(path);
    }
    let map = runner
        .execute(
            session_id,
            &format!("{sub_id}_map"),
            "blood_map",
            &map_args,
            cancel,
            None,
        )
        .await;
    if !map.is_error {
        out.push_str("### blood_map\n");
        out.push_str(map.compressed.text.trim());
        out.push_str("\n\n");
    }
    if let Some(pattern) = &task.pattern {
        let mut grep_args = json!({"pattern": pattern, "limit": 18});
        if let Some(path) = &task.path {
            grep_args["path"] = json!(path);
        }
        let grep = runner
            .execute(
                session_id,
                &format!("{sub_id}_grep"),
                "blood_grep",
                &grep_args,
                cancel,
                None,
            )
            .await;
        if !grep.is_error {
            out.push_str("### blood_grep\n");
            out.push_str(grep.compressed.text.trim());
            out.push_str("\n\n");
        }
    } else if task.path.is_some() {
        let mut find_args = json!({"glob": "**/*", "limit": 24});
        if let Some(path) = &task.path {
            find_args["path"] = json!(path);
        }
        let find = runner
            .execute(
                session_id,
                &format!("{sub_id}_find"),
                "blood_find",
                &find_args,
                cancel,
                None,
            )
            .await;
        if !find.is_error {
            out.push_str("### blood_find\n");
            out.push_str(find.compressed.text.trim());
            out.push_str("\n\n");
        }
    }
    // El Explorador también investiga en internet cuando no hay modelo LLM disponible
    // (nunca en modo mock/pruebas para no depender de la red).
    if allow_web && task.role == SubagentRole::Explorer {
        let mut query: String = task.goal.chars().take(220).collect();
        if let Some(pattern) = &task.pattern {
            query.push(' ');
            query.extend(pattern.chars().take(60));
        }
        let query = query.trim().to_string();
        if !query.is_empty() {
            let web = runner
                .execute(
                    session_id,
                    &format!("{sub_id}_web"),
                    "web_search",
                    &json!({"query": query, "max_results": 4}),
                    cancel,
                    None,
                )
                .await;
            if !web.is_error && !web.compressed.text.trim().is_empty() {
                out.push_str("### web_search\n");
                out.push_str(web.compressed.text.trim());
                out.push_str("\n\n");
            }
        }
    }
    if out.trim().is_empty() {
        out.push_str("(sin hallazgos en esta zona del workspace)");
    }
    let clipped: String = out.chars().take(3200).collect();
    (clipped, 0.0)
}

/// Lista de herramientas deshabilitadas para un sub-agente: las que el rol no
/// permite en el modo actual (incluido `spawn_subagent`) unidas a las
/// deshabilitadas globalmente en Ajustes → Extensiones, sin duplicados.
fn subagent_disabled_tools(
    role: SubagentRole,
    plan_mode: bool,
    rt_disabled: &[String],
) -> Vec<String> {
    let mut disabled: Vec<String> = Vec::new();
    for spec in registry::specs() {
        let name = spec.name;
        if (name == "spawn_subagent" || !role.tool_allowed(name, plan_mode))
            && !disabled.iter().any(|existing| existing == name)
        {
            disabled.push(name.to_string());
        }
    }
    for name in rt_disabled {
        if !disabled.iter().any(|existing| existing == name) {
            disabled.push(name.clone());
        }
    }
    disabled
}

#[allow(clippy::too_many_arguments)]
async fn explore_with_llm(
    client: LlmClient,
    runner: Arc<Runner>,
    fast: crate::agent::models::ResolvedModel,
    fast_spec: ModelSpec,
    project: String,
    session_id: String,
    cancel: CancelFlag,
    sub_id: String,
    mut policy: Policy,
    rt_disabled_tools: Vec<String>,
    control: TurnControl,
    evt_tx: Sender<AgentEvent>,
    turn_id: u64,
    plan_mode: bool,
    task: SubTask,
) -> (String, f64) {
    let role = task.role;
    let max_steps = role.max_steps().max(1);
    // Deshabilitar toda herramienta no permitida para el rol/modo y las
    // deshabilitadas en Ajustes → Extensiones; spawn_subagent nunca se permite
    // dentro de un sub-agente.
    let disabled_tools = subagent_disabled_tools(role, plan_mode, &rt_disabled_tools);
    // Identificador de sesión único por tarea (sin texto libre del modelo).
    let sub_session_id = format!("{session_id}_{sub_id}");
    let focus_path = task
        .path
        .clone()
        .unwrap_or_else(|| "workspace completo".to_string());
    let focus_pattern = task
        .pattern
        .clone()
        .unwrap_or_else(|| "(ninguno)".to_string());
    let mut messages = vec![Message::user(format!(
        "Objetivo: {}\nRuta foco: {}\nPatrón: {}\nPuedes investigar en internet con web_search y web_fetch (cita las URLs) además de las herramientas del workspace permitidas para tu rol. Investiga y responde con un resumen conciso (máx. 220 palabras) con hallazgos, rutas y símbolos.",
        task.goal, focus_path, focus_pattern
    ))];
    let mut cost = 0.0f64;
    let mut final_text = String::new();

    for step in 0..max_steps {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let include_tools = step + 1 < max_steps;
        let req = ChatRequest {
            model: fast.clone(),
            system: role.system_prompt().to_string(),
            project: project.clone(),
            messages: messages.clone(),
            include_tools,
            max_tokens: 1024,
            disabled_tools: disabled_tools.clone(),
            extra_tools: Vec::new(),
            session_id: sub_session_id.clone(),
            reasoning_effort: None,
        };
        let mut text = String::new();
        let mut partial: BTreeMap<usize, PartialCall> = BTreeMap::new();
        let mut stream_usage = TokenUsage::default();
        let mut saw_usage = false;
        let mut on_sub_event = |ev: StreamEvent| match ev {
            StreamEvent::TextDelta(delta) => text.push_str(&delta),
            StreamEvent::ToolCallDelta {
                index,
                id,
                name,
                arguments_delta,
            } => {
                let entry = partial.entry(index).or_default();
                if let Some(id) = id
                    && !id.is_empty()
                {
                    entry.id = Some(id);
                }
                if let Some(name) = name
                    && !name.is_empty()
                {
                    entry.name = Some(name);
                }
                entry.arguments.push_str(&arguments_delta);
            }
            StreamEvent::Usage(usage) => {
                stream_usage = usage;
                saw_usage = true;
            }
            _ => {}
        };
        let result = if req.model.is_local() {
            let mut on_progress = |_progress: crate::ai::local_engine::LocalProgress| {};
            crate::ai::local_engine::stream_local(
                &req,
                &cancel,
                &mut on_sub_event,
                &mut on_progress,
            )
            .await
        } else {
            client.stream_chat(&req, &cancel, &mut on_sub_event).await
        };
        if result.is_err() {
            if final_text.trim().is_empty() {
                final_text = text;
            }
            break;
        }
        let usage = if saw_usage {
            stream_usage
        } else {
            let fixed = estimate_tokens(&req.system) + estimate_tokens(&req.project);
            let history: usize = req.messages.iter().map(Message::estimated_tokens).sum();
            TokenUsage {
                input_uncached_tokens: (fixed + history) as u64,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                completion_tokens: (estimate_tokens(&text) + 8) as u64,
            }
        };
        cost += fast_spec.cost_usd(&usage);

        if !include_tools {
            final_text = text;
            break;
        }
        let calls = parse_sub_calls(partial, &format!("{sub_id}_s{step}"));
        if calls.is_empty() {
            final_text = text;
            break;
        }
        let history_calls: Vec<ToolCall> = calls
            .iter()
            .map(|c| ToolCall {
                id: c.id.clone(),
                name: c.name.clone(),
                arguments: c.raw_args.clone(),
            })
            .collect();
        messages.push(Message::assistant(text.clone(), None, history_calls));
        for call in calls {
            let output = if let Some(err) = &call.parse_error {
                format!("Argumentos inválidos: {err}")
            } else if call.name == "spawn_subagent" || !role.tool_allowed(&call.name, plan_mode) {
                format!(
                    "Herramienta '{}' no permitida para el sub-agente {} en este modo.",
                    call.name,
                    role.label()
                )
            } else if disabled_tools.iter().any(|name| name == &call.name) {
                format!(
                    "Herramienta '{}' está deshabilitada en Ajustes → Extensiones.",
                    call.name
                )
            } else {
                let args = call.args.clone().unwrap_or_else(|| json!({}));
                let decision = policy.evaluate(&call.name, &args);
                let rejected: Option<String> = match decision.effect {
                    Effect::Deny => Some(format!(
                        "Política denegó {}: {}",
                        call.name, decision.reason
                    )),
                    Effect::Ask => {
                        let preview = runner.describe_command(&call.name, &args);
                        let approval = ask_approval(
                            &control,
                            &evt_tx,
                            &call.name,
                            decision.reason.clone(),
                            preview,
                            decision.risk,
                        )
                        .await;
                        if approval == ApprovalDecision::Reject {
                            Some(format!(
                                "El usuario rechazó la ejecución de {}. No la repitas; propone otra alternativa o pide instrucciones.",
                                call.name
                            ))
                        } else {
                            // Recordar aprobaciones Session/Project también en el sub-agente.
                            policy.grant(&call.name, &args, approval);
                            None
                        }
                    }
                    Effect::Allow => None,
                };
                match rejected {
                    Some(message) => message,
                    None => {
                        let exec = runner
                            .execute(
                                &sub_session_id,
                                &format!("{sub_id}_{}", call.id),
                                &call.name,
                                &args,
                                &cancel,
                                None,
                            )
                            .await;
                        // Permitir Rewind de ediciones hechas por subagentes.
                        if !exec.is_error
                            && let Some(snap) = &exec.snapshot
                        {
                            let _ = evt_tx
                                .send(AgentEvent::Checkpoint {
                                    turn_id,
                                    path: snap.path.clone(),
                                    existed: snap.existed,
                                    before: snap.before.clone(),
                                })
                                .await;
                        }
                        let raw = if exec.is_error {
                            format!(
                                "Error al ejecutar {}: {}",
                                call.name,
                                exec.compressed.text.trim()
                            )
                        } else {
                            exec.compressed.text.clone()
                        };
                        // Las skills cargadas bajo demanda no deben perder su cuerpo por
                        // el recorte general; web_fetch/web_search conservan más texto para
                        // que la investigación en internet llegue completa al sub-agente.
                        let max_chars = match call.name.as_str() {
                            "skill" if !exec.is_error => 16_000,
                            "web_fetch" => 8_000,
                            "web_search" => 4_000,
                            _ => 3_000,
                        };
                        raw.chars().take(max_chars).collect::<String>()
                    }
                }
            };
            messages.push(Message::tool_named(call.id, call.name, output));
        }
        if step + 1 >= max_steps {
            final_text = text;
        }
    }
    if final_text.trim().is_empty() {
        // Si el modelo del subagente falla o no devuelve resumen (p. ej. motor
        // local sin respuesta), completar con exploración Blood determinista para
        // no devolver un resultado vacío al agente principal.
        let (fallback, _) =
            explore_deterministic(&runner, &session_id, &cancel, &sub_id, &task, !fast.mock).await;
        final_text = if fallback.trim().is_empty() {
            "(el sub-agente no produjo resumen)".to_string()
        } else {
            fallback
        };
    } else if final_text.chars().count() > SUBAGENT_REPORT_MAX_CHARS {
        // Eficiencia de contexto: el reporte del subagente se reenvía al agente
        // principal; recortarlo evita inflar el prompt con salidas largas.
        final_text = truncate_preview(final_text.trim(), SUBAGENT_REPORT_MAX_CHARS);
    }
    (final_text, cost)
}

/// Recorta una cadena a `max` caracteres añadiendo elipsis si sobra texto.
fn truncate_preview(s: &str, max: usize) -> String {
    let mut out: String = s.chars().take(max).collect();
    if s.chars().count() > max {
        out.push('…');
    }
    out
}

async fn run_question(
    rt: &SessionRuntime,
    call: &ParsedCall,
    args: &Value,
    turn_id: u64,
    evt_tx: &Sender<AgentEvent>,
    control: &TurnControl,
) -> ToolExecution {
    let started = Instant::now();
    let (header, question, options) = parse_question(args);
    let preview_src = if header == "Pregunta" {
        question.clone()
    } else {
        format!("{header} · {question}")
    };
    send(
        evt_tx,
        AgentEvent::ToolStarted {
            turn_id,
            call_id: call.id.clone(),
            tool: "question".to_string(),
            cmd_preview: format!("question · {}", truncate_preview(&preview_src, 80)),
            path: None,
        },
    )
    .await;
    let answer = ask_question(control, evt_tx, header, question, options).await;
    let (is_error, raw_output) = match answer {
        Some(raw) => {
            let trimmed = raw.trim();
            let answer = if trimmed.is_empty() {
                "(sin respuesta)"
            } else {
                trimmed
            };
            (false, format!("Respuesta del usuario: {answer}"))
        }
        None => (
            false,
            "El usuario canceló la pregunta antes de responder.".to_string(),
        ),
    };
    let compressed = compress_tool_output(
        "question",
        &raw_output,
        is_error,
        &rt.runner.artifact_dir(&rt.session_id),
        &call.id,
    );
    let duration_us = started.elapsed().as_micros().max(1) as u64;
    send(
        evt_tx,
        AgentEvent::ToolFinished {
            call_id: call.id.clone(),
            status: ToolStatus::Ok,
            duration_us,
            raw_bytes: compressed.raw_bytes,
            compressed_bytes: compressed.compressed_bytes,
            tokens_before: compressed.tokens_before,
            tokens_after: compressed.tokens_after,
            saved_tokens: compressed.saved_tokens(),
            output: compressed.text.clone(),
            artifact: compressed
                .artifact
                .as_ref()
                .map(|p| p.to_string_lossy().to_string()),
            diff: None,
        },
    )
    .await;
    ToolExecution {
        is_error: false,
        duration_us,
        raw_bytes: compressed.raw_bytes,
        compressed,
        diff: None,
        verify_passed: None,
        cancelled: control.is_cancelled(),
        snapshot: None,
    }
}

async fn run_spawn_subagent(
    rt: &SessionRuntime,
    call: &ParsedCall,
    args: &Value,
    turn_id: u64,
    evt_tx: &Sender<AgentEvent>,
    control: &TurnControl,
) -> (ToolExecution, f64) {
    let started = Instant::now();
    // En PLAN (solo lectura de código) cualquier sub-agente se fuerza a Explorador.
    let plan_mode = rt.agent_mode.is_plan();
    let mut tasks = parse_subtasks(args);
    let mut forced_by_plan = false;
    for task in &mut tasks {
        if plan_mode && task.role != SubagentRole::Explorer {
            task.role = SubagentRole::Explorer;
            forced_by_plan = true;
        }
    }
    let mut role_labels: Vec<&'static str> = Vec::new();
    for task in &tasks {
        let label = task.role.label();
        if !role_labels.contains(&label) {
            role_labels.push(label);
        }
    }
    let roles_label = if role_labels.is_empty() {
        SubagentRole::Explorer.label().to_string()
    } else {
        role_labels.join(", ")
    };
    let plan_suffix = if forced_by_plan {
        " (PLAN fuerza solo lectura)"
    } else {
        ""
    };
    let fast_model: Option<(ModelSpec, crate::agent::models::ResolvedModel)> =
        rt.pick_subagent_model().and_then(|spec| {
            rt.resolve_model(&spec)
                .ok()
                .filter(|r| !r.mock)
                .map(|r| (spec, r))
        });
    let use_llm = !rt.is_mock() && fast_model.is_some();
    let fast_label = if use_llm {
        fast_model
            .as_ref()
            .map(|(spec, _)| spec.display.clone())
            .unwrap_or_else(|| "exploración Blood determinista".to_string())
    } else {
        "exploración Blood determinista".to_string()
    };
    send(
        evt_tx,
        AgentEvent::ToolStarted {
            turn_id,
            call_id: call.id.clone(),
            tool: call.name.clone(),
            cmd_preview: format!(
                "spawn_subagent ×{} · {}{} · {}",
                tasks.len(),
                roles_label,
                plan_suffix,
                fast_label.clone()
            ),
            path: None,
        },
    )
    .await;

    let allow_web = !rt.is_mock();
    let futures_iter = tasks.into_iter().enumerate().map(|(idx, task)| {
        let client = rt.client.clone();
        let runner = rt.runner.clone();
        let cancel = control.cancel.clone();
        let session_id = rt.session_id.clone();
        let project = rt.context.project_context.clone();
        let policy = rt.policy.clone();
        let rt_disabled_tools = rt.disabled_tools.clone();
        let task_control = control.clone();
        let task_evt_tx = evt_tx.clone();
        let sub_id = format!("{}_{}", call.id, idx);
        let task_model = if use_llm { fast_model.clone() } else { None };
        async move {
            let label = format!("[{}] {}", task.role.label(), task.label);
            let (body, cost) = if let Some((spec, resolved)) = task_model {
                explore_with_llm(
                    client,
                    runner.clone(),
                    resolved,
                    spec,
                    project,
                    session_id.clone(),
                    cancel.clone(),
                    sub_id.clone(),
                    policy,
                    rt_disabled_tools,
                    task_control,
                    task_evt_tx,
                    turn_id,
                    plan_mode,
                    task.clone(),
                )
                .await
            } else {
                explore_deterministic(&runner, &session_id, &cancel, &sub_id, &task, allow_web)
                    .await
            };
            (label, body, cost)
        }
    });
    let outcomes = join_all(futures_iter).await;
    let mut text = String::new();
    let mut total_cost = 0.0f64;
    let mut count = 0usize;
    for (idx, (label, body, cost)) in outcomes.into_iter().enumerate() {
        total_cost += cost;
        count += 1;
        text.push_str(&format!(
            "## Sub-agente {} — {}\n{}\n\n",
            idx + 1,
            label,
            body.trim()
        ));
        let _ = evt_tx.try_send(AgentEvent::ToolOutput {
            call_id: call.id.clone(),
            stream: OutputStream::Stdout,
            delta: format!("✓ Sub-agente {} — {}\n", idx + 1, label),
        });
    }
    let mode_label = if use_llm {
        format!("modelo rápido {fast_label}")
    } else {
        "exploración determinista Blood".to_string()
    };
    let full = format!(
        "spawn_subagent: {count} sub-agente(s) en paralelo · roles: {roles_label}{plan_suffix} · {mode_label}\n\n{text}"
    );
    let compressed = compress_tool_output(
        "spawn_subagent",
        &full,
        false,
        &rt.runner.artifact_dir(&rt.session_id),
        &call.id,
    );
    let duration_us = started.elapsed().as_micros().max(1) as u64;
    send(
        evt_tx,
        AgentEvent::ToolFinished {
            call_id: call.id.clone(),
            status: if control.is_cancelled() {
                ToolStatus::Cancelled
            } else {
                ToolStatus::Ok
            },
            duration_us,
            raw_bytes: compressed.raw_bytes,
            compressed_bytes: compressed.compressed_bytes,
            tokens_before: compressed.tokens_before,
            tokens_after: compressed.tokens_after,
            saved_tokens: compressed.saved_tokens(),
            output: compressed.text.clone(),
            artifact: compressed
                .artifact
                .as_ref()
                .map(|p| p.to_string_lossy().to_string()),
            diff: None,
        },
    )
    .await;
    let exec = ToolExecution {
        is_error: false,
        duration_us,
        raw_bytes: compressed.raw_bytes,
        compressed,
        diff: None,
        verify_passed: None,
        cancelled: control.is_cancelled(),
        snapshot: None,
    };
    (exec, total_cost)
}

fn summary_instruction() -> String {
    format!(
        "{SUMMARY_INSTRUCTION_MARKER} ACTUAL. Crea un resumen estructurado y conciso del historial para continuar la tarea sin perder información. Usa exactamente estas secciones: ## Objetivo, ## Restricciones, ## Decisiones, ## Cambios (archivos y símbolos), ## Verificación (comandos y resultado), ## Bloqueo y próximo paso, ## Archivos relevantes. Conserva literalmente las rutas y los diffs recientes; las reglas de AGENTS.md/SKILL.md viven fuera del historial y se mantienen intactas. No inventes datos; si algo no se hizo, indícalo. No llames herramientas: responde solo con el resumen."
    )
}

/// Compacta el historial si hay algo eliminable. Devuelve `false` sin llamar al
/// modelo ni emitir eventos cuando todo cabe en `keep_recent_budget()` (el exceso,
/// si lo hay, está en el prefijo fijo).
async fn compact_context(
    rt: &mut SessionRuntime,
    turn_id: u64,
    control: &TurnControl,
    evt_tx: &Sender<AgentEvent>,
    tools_tokens: usize,
    mut turn_cost: Option<&mut f64>,
) -> bool {
    let history_len = rt.context.messages.len();
    if history_len <= 2 || rt.context.history_removable_tokens() == 0 {
        return false;
    }
    let before = rt.context.estimate_all(tools_tokens);
    let mut summary: Option<String> = None;

    if !rt.is_mock() && rt.has_catalog() {
        summary = llm_summary(rt, control, evt_tx, turn_id, &mut turn_cost).await;
    }
    let summary = match summary {
        Some(s) if !s.trim().is_empty() => s,
        _ => rt.context.deterministic_summary(),
    };
    let (removed, kept) = rt.context.apply_compaction(&summary);
    if removed == 0 {
        // Defensivo: `would_compact` y `apply_compaction` comparten criterio.
        return false;
    }
    let after = rt.context.estimate_all(tools_tokens);
    send(
        evt_tx,
        AgentEvent::Compaction {
            before_tokens: before,
            after_tokens: after,
            summary: summary.chars().take(1200).collect(),
        },
    )
    .await;
    send(
        evt_tx,
        AgentEvent::Notice {
            text: format!(
                "Contexto compactado: ~{before} → ~{after} tokens ({removed} mensajes resumidos, {kept} recientes conservados)."
            ),
            is_error: false,
        },
    )
    .await;
    true
}

/// Sistema mínimo del resumen: las reglas/memoria del proyecto no forman parte
/// del historial resumido y no hace falta reenviarlas a este modelo auxiliar.
const SUMMARY_SYSTEM_PROMPT: &str = "Eres Kitsune, un agente de código. Resumes historiales de conversación para continuar una tarea sin perder información esencial. Responde solo con el resumen estructurado, en español y sin llamar herramientas.";
/// Salida máxima del resumen (modesta para no pagar una respuesta larga).
const SUMMARY_MAX_TOKENS: u32 = 1600;
/// Presupuesto de caracteres del historial condensado que se envía al resumidor.
const SUMMARY_INPUT_BUDGET_CHARS: usize = 12_000;
/// Los mensajes más recientes conservan extractos más amplios.
const SUMMARY_RECENT_MESSAGES: usize = 6;
const SUMMARY_MESSAGE_CHARS: usize = 1_200;
const SUMMARY_TOOL_OLD_CHARS: usize = 280;
const SUMMARY_TOOL_RECENT_CHARS: usize = 520;

/// Elige el modelo del resumen: preferentemente el modelo rápido/económico de
/// subagentes con credenciales activas; si no hay, cae al modelo principal.
fn summary_model(rt: &SessionRuntime) -> Option<(ModelSpec, crate::agent::models::ResolvedModel)> {
    if let Some(spec) = rt.pick_subagent_model()
        && !spec.is_mock()
        && let Ok(resolved) = rt.resolve_model(&spec)
        && !resolved.mock
    {
        return Some((spec, resolved));
    }
    let main = rt.active_model()?.clone();
    let resolved = rt.resolve_model(&main).ok()?;
    Some((main, resolved))
}

/// Resumen mínimo de una llamada a herramienta a partir de sus argumentos
/// (nombre + ruta/patrón/consulta/acción relevantes, sin volcar argumentos largos).
fn summary_tool_call_digest(call: &ToolCall) -> String {
    let mut detail = String::new();
    if let Ok(args) = serde_json::from_str::<Value>(&call.arguments) {
        for key in [
            "action", "path", "file", "pattern", "query", "command", "name", "id", "lang", "mode",
        ] {
            if let Some(value) = args.get(key).and_then(|v| v.as_str()) {
                let value = value.trim();
                if value.is_empty() {
                    continue;
                }
                if !detail.is_empty() {
                    detail.push_str(", ");
                }
                detail.push_str(key);
                detail.push('=');
                detail.push_str(&truncate_preview(value, 80));
                if detail.len() >= 180 {
                    break;
                }
            }
        }
    }
    if detail.is_empty() {
        call.name.clone()
    } else {
        format!("{}({detail})", call.name)
    }
}

/// Bloque condensado de un mensaje para el resumen (sin `reasoning`, que nunca
/// forma parte del prompt enviado al proveedor).
fn summary_message_block(msg: &Message, recent: bool) -> Option<String> {
    match msg.role {
        Role::User => {
            let text = truncate_preview(msg.content.trim(), SUMMARY_MESSAGE_CHARS);
            if text.is_empty() {
                None
            } else {
                Some(format!("[usuario]\n{text}"))
            }
        }
        Role::Assistant => {
            let mut out = String::new();
            let text = truncate_preview(msg.content.trim(), SUMMARY_MESSAGE_CHARS);
            if !text.is_empty() {
                out.push_str("[asistente]\n");
                out.push_str(&text);
            }
            if !msg.tool_calls.is_empty() {
                let calls: Vec<String> = msg
                    .tool_calls
                    .iter()
                    .take(8)
                    .map(summary_tool_call_digest)
                    .collect();
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str("[llamadas] ");
                out.push_str(&calls.join("; "));
                if msg.tool_calls.len() > 8 {
                    out.push_str(&format!(" (+{} más)", msg.tool_calls.len() - 8));
                }
            }
            if out.is_empty() { None } else { Some(out) }
        }
        Role::Tool => {
            let tool = msg.tool_name.as_deref().unwrap_or("herramienta");
            let max_chars = if recent {
                SUMMARY_TOOL_RECENT_CHARS
            } else {
                SUMMARY_TOOL_OLD_CHARS
            };
            let content = msg.content.trim();
            let body = truncate_preview(content, max_chars);
            let head: String = content.chars().take(240).collect();
            let failed = head.starts_with("Error")
                || head.starts_with("ERROR")
                || head.contains("ERROR:")
                || head.contains("error:");
            let status = if failed { " · error" } else { "" };
            Some(format!(
                "[resultado {tool}{status} · ~{} tokens]\n{body}",
                estimate_tokens(content)
            ))
        }
    }
}

fn is_real_user_message(msg: &Message) -> bool {
    msg.role == Role::User
        && !msg.is_internal()
        && !msg
            .content
            .starts_with(crate::agent::context::SUMMARY_PREFIX)
}

/// Pistas estructuradas deterministas (objetivo, peticiones recientes, archivos,
/// verificaciones y último estado) sin incluir `reasoning`.
fn summary_hints(messages: &[Message]) -> String {
    let mut out = String::new();
    if let Some(first_user) = messages.iter().find(|m| is_real_user_message(m)) {
        let line = collapse_summary_text(&first_user.content, 400);
        if !line.is_empty() {
            out.push_str("- Objetivo inicial: ");
            out.push_str(&line);
            out.push('\n');
        }
    }
    let mut recent_user: Vec<String> = messages
        .iter()
        .rev()
        .filter(|m| is_real_user_message(m))
        .map(|m| collapse_summary_text(&m.content, 220))
        .filter(|line| !line.is_empty())
        .take(3)
        .collect();
    recent_user.reverse();
    if recent_user.len() > 1 {
        out.push_str("- Peticiones recientes del usuario:\n");
        for line in recent_user {
            out.push_str("  - ");
            out.push_str(&line);
            out.push('\n');
        }
    }
    let mut files: Vec<String> = Vec::new();
    let mut verifications: Vec<String> = Vec::new();
    for msg in messages {
        for call in &msg.tool_calls {
            let Ok(value) = serde_json::from_str::<Value>(&call.arguments) else {
                continue;
            };
            match call.name.as_str() {
                "edit_file" | "write_file" | "read_file" => {
                    if let Some(path) = value.get("path").and_then(|v| v.as_str()) {
                        let entry =
                            format!("{} ({})", truncate_preview(path.trim(), 100), call.name);
                        if !files.iter().any(|existing| existing == &entry) && files.len() < 20 {
                            files.push(entry);
                        }
                    }
                }
                "blood_verify" => {
                    let mode = value
                        .get("mode")
                        .and_then(|v| v.as_str())
                        .unwrap_or("check");
                    let lang = value.get("lang").and_then(|v| v.as_str()).unwrap_or("auto");
                    verifications.push(format!("blood_verify {lang}:{mode}"));
                }
                "exec_shell" => {
                    if let Some(command) = value.get("command").and_then(|v| v.as_str()) {
                        verifications.push(format!(
                            "exec_shell: {}",
                            truncate_preview(command.trim(), 80)
                        ));
                    }
                }
                _ => {}
            }
        }
    }
    if !files.is_empty() {
        out.push_str("- Archivos relevantes: ");
        out.push_str(&files.join(", "));
        out.push('\n');
    }
    if !verifications.is_empty() {
        let start = verifications.len().saturating_sub(6);
        out.push_str("- Verificaciones/comandos recientes: ");
        out.push_str(&verifications[start..].join("; "));
        out.push('\n');
    }
    if let Some(last_assistant) = messages
        .iter()
        .rev()
        .find(|m| m.role == Role::Assistant && !m.content.trim().is_empty())
    {
        let line = collapse_summary_text(&last_assistant.content, 500);
        if !line.is_empty() {
            out.push_str("- Último estado del asistente: ");
            out.push_str(&line);
            out.push('\n');
        }
    }
    out
}

fn collapse_summary_text(text: &str, max_chars: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_preview(collapsed.trim(), max_chars)
}

/// Construye la entrada compacta del resumen: objetivo inicial + mensajes
/// recientes completos (acotados) + ventana de mensajes previos dentro de un
/// presupuesto de caracteres + pistas deterministas. Nunca clona el historial
/// crudo ni incluye `reasoning`.
fn build_summary_input(context: &ContextManager) -> String {
    let messages = &context.messages;
    let len = messages.len();
    let first_user_idx = messages.iter().position(is_real_user_message);
    let mut used = 0usize;
    let mut pinned: Option<String> = None;
    if let Some(idx) = first_user_idx
        && let Some(block) = summary_message_block(&messages[idx], false)
    {
        used += block.chars().count() + 2;
        pinned = Some(block);
    }
    let mut blocks: Vec<String> = Vec::new();
    let mut omitted = 0usize;
    for idx in (0..len).rev() {
        if Some(idx) == first_user_idx {
            continue;
        }
        if used >= SUMMARY_INPUT_BUDGET_CHARS {
            omitted += 1;
            continue;
        }
        let recent = len - idx <= SUMMARY_RECENT_MESSAGES;
        let Some(block) = summary_message_block(&messages[idx], recent) else {
            continue;
        };
        let cost = block.chars().count() + 2;
        if used + cost > SUMMARY_INPUT_BUDGET_CHARS {
            omitted += 1;
            continue;
        }
        used += cost;
        blocks.push(block);
    }
    blocks.reverse();
    let mut out = String::new();
    if let Some(pinned) = pinned {
        out.push_str(&pinned);
        out.push_str("\n\n");
    }
    if omitted > 0 {
        out.push_str(&format!(
            "[{omitted} mensajes intermedios omitidos por presupuesto; usa las pistas estructuradas]\n\n"
        ));
    }
    out.push_str(&blocks.join("\n\n"));
    let hints = summary_hints(messages);
    if !hints.trim().is_empty() {
        out.push_str("\n\n## Pistas estructuradas (deterministas)\n");
        out.push_str(&hints);
    }
    out
}

async fn llm_summary(
    rt: &mut SessionRuntime,
    control: &TurnControl,
    evt_tx: &Sender<AgentEvent>,
    turn_id: u64,
    turn_cost: &mut Option<&mut f64>,
) -> Option<String> {
    // La ventana de telemetría sigue siendo la del modelo activo de la sesión
    // aunque el resumen lo haga un modelo auxiliar más barato.
    let session_window = rt.active_model().map(|m| m.context_window).unwrap_or(0);
    let (model, resolved) = summary_model(rt)?;
    let prompt = format!(
        "{}\n\n# Historial a resumir (extractos acotados)\n\n{}",
        summary_instruction(),
        build_summary_input(&rt.context)
    );
    let req = ChatRequest {
        model: resolved,
        system: SUMMARY_SYSTEM_PROMPT.to_string(),
        project: String::new(),
        messages: vec![Message::user(prompt)],
        include_tools: false,
        max_tokens: SUMMARY_MAX_TOKENS,
        disabled_tools: Vec::new(),
        extra_tools: Vec::new(),
        session_id: format!("{}_summary", rt.session_id),
        reasoning_effort: None,
    };
    let mut text = String::new();
    let mut collected_usage = TokenUsage::default();
    let cancel = control.cancel.clone();
    let mut on_summary_event = |ev: StreamEvent| match ev {
        StreamEvent::TextDelta(delta) => text.push_str(&delta),
        StreamEvent::Usage(usage) => collected_usage = usage,
        _ => {}
    };
    let result = if req.model.is_local() {
        let mut on_progress = |_progress: crate::ai::local_engine::LocalProgress| {};
        crate::ai::local_engine::stream_local(
            &req,
            &cancel,
            &mut on_summary_event,
            &mut on_progress,
        )
        .await
    } else {
        rt.client
            .stream_chat(&req, &cancel, &mut on_summary_event)
            .await
    };
    match result {
        Ok(outcome) => {
            let usage = if outcome.saw_usage && outcome.usage.context_tokens() > 0 {
                outcome.usage
            } else if collected_usage.context_tokens() > 0 {
                collected_usage
            } else {
                rt.estimated_usage_for(&req, &text, "", 0)
            };
            let cost = model.cost_usd(&usage);
            rt.session_cost_usd += cost;
            if let Some(tc) = turn_cost.as_deref_mut() {
                *tc += cost;
            }
            let telemetry = rt.telemetry(
                None,
                0.0,
                &usage,
                turn_cost.as_deref().copied().unwrap_or(0.0),
                session_window,
            );
            rt.last_usage = telemetry.clone();
            send(evt_tx, AgentEvent::Usage { telemetry }).await;
            let _ = turn_id;
            let _ = evt_tx;
            if text.trim().is_empty() {
                None
            } else {
                Some(text)
            }
        }
        Err(err) => {
            send(
                evt_tx,
                AgentEvent::Notice {
                    text: format!(
                        "No se pudo resumir con el modelo ({err}); usando resumen determinista."
                    ),
                    is_error: false,
                },
            )
            .await;
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normaliza_esfuerzo_de_razonamiento() {
        for valid in [
            "auto", "off", "low", "medium", "high", "max", "minimal", "xhigh", "none",
        ] {
            assert_eq!(normalize_reasoning_effort(valid), valid);
            assert_eq!(
                normalize_reasoning_effort(&format!("  {}  ", valid.to_ascii_uppercase())),
                valid
            );
        }
        assert_eq!(normalize_reasoning_effort(""), "auto");
        assert_eq!(normalize_reasoning_effort("   "), "auto");
        assert_eq!(normalize_reasoning_effort("ultra"), "auto");
        assert_eq!(normalize_reasoning_effort("medium-high"), "auto");
    }

    /// Catálogo de pruebas con el mock interno (índice 0) al frente del catálogo real.
    fn catalog_with_mock() -> Vec<ModelSpec> {
        let mut models = vec![crate::agent::models::test_mock_model()];
        models.extend(crate::agent::models::build_catalog());
        models
    }

    #[tokio::test]
    async fn mock_end_to_end_ejecuta_blood_y_termina() {
        let dir = std::env::temp_dir().join(format!("kitsune-engine-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(dir.join("Cargo.toml"), "[package]\nname=\"x\"\n");
        let _ = std::fs::write(dir.join("lib.rs"), "pub fn hola() {}\n");
        let state = dir.join("state");
        let config = EngineConfig {
            workspace: dir.clone(),
            state_dir: state,
            models: catalog_with_mock(),
            selected_model: 0,
            mode: AutonomyMode::AutoApprove,
        };
        let (cmd_tx, cmd_rx) = async_channel::bounded(16);
        let (evt_tx, evt_rx) = async_channel::bounded(4096);
        let handle = match spawn_engine(config, cmd_rx, evt_tx) {
            Ok(h) => h,
            Err(e) => panic!("no se pudo arrancar engine: {e}"),
        };
        let _ = cmd_tx
            .send(Command::Submit {
                text: "mapea el proyecto".to_string(),
                mode: AutonomyMode::AutoApprove,
                agent_mode: AgentMode::Build,
                model: "kitsune-mock".to_string(),
                attachments: Vec::new(),
            })
            .await;
        let mut finished = false;
        let mut tool_finished = 0usize;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(500), evt_rx.recv()).await {
                Ok(Ok(AgentEvent::TurnFinished {
                    stop_reason,
                    verified,
                    ..
                })) => {
                    assert_eq!(stop_reason, StopReason::Completed);
                    assert!(verified);
                    finished = true;
                    break;
                }
                Ok(Ok(AgentEvent::ToolFinished { .. })) => tool_finished += 1,
                Ok(Ok(_)) => {}
                _ => {}
            }
        }
        assert!(finished, "el turno mock no terminó a tiempo");
        assert!(
            tool_finished >= 2,
            "esperaba al menos 2 tools, hubo {tool_finished}"
        );
        drop(cmd_tx);
        let _ = handle.await;
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn modo_ask_pide_aprobacion_y_continua_tras_permitir() {
        let dir = std::env::temp_dir().join(format!("kitsune-engine-ask-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(dir.join("src"));
        let _ = std::fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname=\"askfixture\"\nversion=\"0.1.0\"\nedition=\"2021\"\n",
        );
        let _ = std::fs::write(
            dir.join("src").join("lib.rs"),
            "pub fn ok() -> bool { true }\n",
        );
        let config = EngineConfig {
            workspace: dir.clone(),
            state_dir: dir.join("state"),
            models: catalog_with_mock(),
            selected_model: 0,
            mode: AutonomyMode::Ask,
        };
        let (cmd_tx, cmd_rx) = async_channel::bounded(16);
        let (evt_tx, evt_rx) = async_channel::bounded(8192);
        let handle = spawn_engine(config, cmd_rx, evt_tx).expect("spawn engine");
        let _ = cmd_tx
            .send(Command::Submit {
                text: "verifica el proyecto".to_string(),
                mode: AutonomyMode::Ask,
                agent_mode: AgentMode::Build,
                model: "kitsune-mock".to_string(),
                attachments: Vec::new(),
            })
            .await;
        let mut approval_seen = false;
        let mut finished: Option<(StopReason, bool)> = None;
        let mut tools_ok: Vec<String> = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(500), evt_rx.recv()).await {
                Ok(Ok(AgentEvent::ApprovalRequested { request })) => {
                    approval_seen = true;
                    assert_eq!(
                        request.tool, "blood_verify",
                        "solo blood_verify debe pedir aprobación en Ask"
                    );
                    let _ = cmd_tx
                        .send(Command::Decide {
                            request_id: request.id,
                            decision: ApprovalDecision::Once,
                        })
                        .await;
                }
                Ok(Ok(AgentEvent::ToolFinished {
                    call_id, status, ..
                })) => {
                    if status == ToolStatus::Ok {
                        tools_ok.push(call_id);
                    }
                }
                Ok(Ok(AgentEvent::TurnFinished {
                    stop_reason,
                    verified,
                    ..
                })) => {
                    finished = Some((stop_reason, verified));
                    break;
                }
                Ok(Ok(_)) => {}
                Ok(Err(_)) => break,
                Err(_) => {}
            }
        }
        assert!(
            approval_seen,
            "Ask debe solicitar aprobación para blood_verify"
        );
        assert_eq!(
            finished,
            Some((StopReason::Completed, true)),
            "tools ok: {tools_ok:?}"
        );
        drop(cmd_tx);
        let _ = handle.await;
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn spawn_subagent_determinista_en_mock_consolida_resultados() {
        let dir =
            std::env::temp_dir().join(format!("kitsune-subagent-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(dir.join("src"));
        let _ = std::fs::write(dir.join("Cargo.toml"), "[package]\nname=\"x\"\n");
        let _ = std::fs::write(dir.join("src").join("lib.rs"), "pub fn hola() {}\n");
        let config = EngineConfig {
            workspace: dir.clone(),
            state_dir: dir.join("state"),
            models: catalog_with_mock(),
            selected_model: 0,
            mode: AutonomyMode::AutoApprove,
        };
        let client = LlmClient::new().expect("cliente");
        let rt = SessionRuntime::new(config, client);
        let (evt_tx, evt_rx) = async_channel::bounded(256);
        let control = TurnControl::new();
        let args = json!({
            "tasks": [
                {"goal": "Explora el módulo src", "path": "src", "pattern": "fn "},
                {"goal": "Resume la raíz", "path": "."}
            ]
        });
        let call = ParsedCall {
            id: "sub_call".to_string(),
            name: "spawn_subagent".to_string(),
            raw_args: args.to_string(),
            args: Some(args.clone()),
            parse_error: None,
        };
        let (exec, cost) = run_spawn_subagent(&rt, &call, &args, 1, &evt_tx, &control).await;
        assert!(
            !exec.is_error,
            "subagente no debe fallar: {}",
            exec.compressed.text
        );
        assert_eq!(cost, 0.0, "mock no debe consumir coste");
        let text = &exec.compressed.text;
        assert!(text.contains("Sub-agente 1"), "salida: {text}");
        assert!(text.contains("Sub-agente 2"), "salida: {text}");
        let mut started = 0;
        let mut finished = 0;
        while let Ok(ev) = evt_rx.try_recv() {
            match ev {
                AgentEvent::ToolStarted { tool, .. } if tool == "spawn_subagent" => started += 1,
                AgentEvent::ToolFinished { call_id, .. } if call_id == "sub_call" => finished += 1,
                _ => {}
            }
        }
        assert_eq!(started, 1);
        assert_eq!(finished, 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn parse_subtasks_respeta_limite_roles_y_aliases() {
        let args = json!({
            "agent": "general",
            "tasks": [
                {"goal": "Uno", "agent": "tester"},
                {"instruction": "Dos", "role": "explorer"},
                {"goal": "   "},
                {"task": "Tres"},
                {"goal": "Cuatro"},
                {"goal": "Cinco"},
                {"goal": "Seis"},
                {"goal": "Siete"}
            ]
        });
        let tasks = parse_subtasks(&args);
        assert_eq!(tasks.len(), 6, "máximo 6 sub-tareas por llamada");
        assert_eq!(tasks[0].role, SubagentRole::Tester);
        assert_eq!(tasks[0].goal, "Uno");
        assert_eq!(tasks[1].role, SubagentRole::Explorer);
        assert_eq!(tasks[1].goal, "Dos");
        assert_eq!(tasks[2].goal, "Tres");
        assert_eq!(tasks[2].role, SubagentRole::General);
        assert_eq!(tasks[5].goal, "Seis");
        assert!(!tasks.iter().any(|task| task.goal == "Siete"));
        assert!(!tasks.iter().any(|task| task.goal.trim().is_empty()));

        // Sin `tasks`: una única tarea a partir de `goal` y rol Explorador por defecto.
        let single = parse_subtasks(&json!({"goal": "Revisa el paquete"}));
        assert_eq!(single.len(), 1);
        assert_eq!(single[0].goal, "Revisa el paquete");
        assert_eq!(single[0].role, SubagentRole::Explorer);
        // Sin objetivo: usa el objetivo por defecto (no queda vacío).
        let fallback = parse_subtasks(&json!({}));
        assert_eq!(fallback.len(), 1);
        assert!(!fallback[0].goal.trim().is_empty());
    }

    #[tokio::test]
    async fn spawn_subagent_limita_seis_tareas_y_consolida_con_roles() {
        let dir =
            std::env::temp_dir().join(format!("kitsune-subagent-seis-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(dir.join("src"));
        let _ = std::fs::write(dir.join("Cargo.toml"), "[package]\nname=\"x\"\n");
        let _ = std::fs::write(dir.join("src").join("lib.rs"), "pub fn hola() {}\n");
        let config = EngineConfig {
            workspace: dir.clone(),
            state_dir: dir.join("state"),
            models: catalog_with_mock(),
            selected_model: 0,
            mode: AutonomyMode::AutoApprove,
        };
        let rt = SessionRuntime::new(config, LlmClient::new().expect("cliente"));
        let (evt_tx, evt_rx) = async_channel::bounded(256);
        let control = TurnControl::new();
        let args = json!({
            "agent": "general",
            "tasks": [
                {"goal": "Tarea 1", "path": "src", "agent": "tester"},
                {"goal": "Tarea 2", "path": "src", "agent": "explorer"},
                {"goal": "Tarea 3", "path": "."},
                {"goal": "Tarea 4", "path": "."},
                {"goal": "Tarea 5", "path": "."},
                {"goal": "Tarea 6", "path": "."},
                {"goal": "Tarea 7", "path": "."},
                {"goal": "Tarea 8", "path": "."}
            ]
        });
        let call = ParsedCall {
            id: "sub_seis".to_string(),
            name: "spawn_subagent".to_string(),
            raw_args: args.to_string(),
            args: Some(args.clone()),
            parse_error: None,
        };
        let (exec, cost) = run_spawn_subagent(&rt, &call, &args, 1, &evt_tx, &control).await;
        assert!(!exec.is_error, "no debe fallar: {}", exec.compressed.text);
        assert_eq!(cost, 0.0);
        let text = &exec.compressed.text;
        assert!(
            text.contains("spawn_subagent: 6 sub-agente(s) en paralelo"),
            "debe limitar a 6 tareas: {text}"
        );
        assert!(
            text.contains("Tester, Explorador, General"),
            "debe consolidar los roles en orden: {text}"
        );
        assert!(text.contains("exploración determinista Blood"), "{text}");
        assert!(text.contains("Sub-agente 1 — [Tester] Tarea 1"), "{text}");
        assert!(text.contains("Sub-agente 6 — [General] Tarea 6"), "{text}");
        assert!(
            !text.contains("Tarea 7"),
            "no debe ejecutar la séptima: {text}"
        );
        assert!(
            text.contains("### blood_map") && text.contains("hola"),
            "el subagente determinista debe explorar el fixture: {text}"
        );

        let mut preview = String::new();
        let mut started = 0usize;
        let mut outputs = 0usize;
        let mut finished = 0usize;
        while let Ok(ev) = evt_rx.try_recv() {
            match ev {
                AgentEvent::ToolStarted {
                    tool, cmd_preview, ..
                } if tool == "spawn_subagent" => {
                    started += 1;
                    preview = cmd_preview;
                }
                AgentEvent::ToolOutput { call_id, delta, .. } if call_id == "sub_seis" => {
                    if delta.contains("✓ Sub-agente") {
                        outputs += 1;
                    }
                }
                AgentEvent::ToolFinished {
                    call_id, status, ..
                } if call_id == "sub_seis" => {
                    finished += 1;
                    assert_eq!(status, ToolStatus::Ok);
                }
                _ => {}
            }
        }
        assert_eq!(started, 1);
        assert_eq!(finished, 1);
        assert_eq!(outputs, 6, "un aviso de finalización por sub-agente");
        assert!(preview.contains("×6"), "preview con 6 tareas: {preview}");
        assert!(
            preview.contains("Tester, Explorador, General"),
            "preview con roles: {preview}"
        );
        assert!(
            preview.contains("exploración Blood determinista"),
            "{preview}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn spawn_subagent_cancelado_marca_estado_cancelled() {
        let dir =
            std::env::temp_dir().join(format!("kitsune-subagent-cancel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(dir.join("src"));
        let _ = std::fs::write(dir.join("Cargo.toml"), "[package]\nname=\"x\"\n");
        let _ = std::fs::write(dir.join("src").join("lib.rs"), "pub fn hola() {}\n");
        let config = EngineConfig {
            workspace: dir.clone(),
            state_dir: dir.join("state"),
            models: catalog_with_mock(),
            selected_model: 0,
            mode: AutonomyMode::AutoApprove,
        };
        let rt = SessionRuntime::new(config, LlmClient::new().expect("cliente"));
        let (evt_tx, evt_rx) = async_channel::bounded(64);
        let control = TurnControl::new();
        control.cancel();
        let args = json!({"goal": "Explora", "path": "src"});
        let call = ParsedCall {
            id: "sub_cancel".to_string(),
            name: "spawn_subagent".to_string(),
            raw_args: args.to_string(),
            args: Some(args.clone()),
            parse_error: None,
        };
        let (exec, _cost) = run_spawn_subagent(&rt, &call, &args, 1, &evt_tx, &control).await;
        assert!(exec.cancelled, "debe reflejar cancelación en la ejecución");
        let mut cancelled_event = false;
        while let Ok(ev) = evt_rx.try_recv() {
            if let AgentEvent::ToolFinished {
                call_id, status, ..
            } = ev
                && call_id == "sub_cancel"
            {
                cancelled_event = status == ToolStatus::Cancelled;
            }
        }
        assert!(cancelled_event, "ToolFinished debe informar Cancelled");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Prueba EN VIVO contra NVIDIA NIM (ignorada por defecto; requiere NVIDIA_API_KEY).
    /// Ejecutar: cargo test -p kitsune-desktop live_nvidia -- --ignored --nocapture
    #[tokio::test]
    #[ignore = "en vivo: requiere NVIDIA_API_KEY y red"]
    async fn live_nvidia_streaming_y_herramientas() {
        let key = std::env::var("NVIDIA_API_KEY").unwrap_or_default();
        if key.trim().is_empty() {
            eprintln!("[live] NVIDIA_API_KEY no definida; test omitido");
            return;
        }
        let dir = std::env::temp_dir().join(format!(
            "kitsune-live-nvidia-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0)
        ));
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::create_dir_all(dir.join("src"));
        let _ = std::fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"kitsune-live-fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        let _ = std::fs::write(
            dir.join("src").join("lib.rs"),
            "pub fn fixture() -> u32 { 42 }\n",
        );
        let _ = std::fs::write(
            dir.join("nota.txt"),
            "Kitsune V2 usa Blood para sus herramientas CLI.\n",
        );
        let state = dir.join("state");
        let models = crate::agent::models::build_catalog();
        let selected = models
            .iter()
            .position(|m| m.id == "nvidia/nemotron-3.5-lightning-30b-a3b")
            .unwrap_or(0);
        let config = EngineConfig {
            workspace: dir.clone(),
            state_dir: state,
            models,
            selected_model: selected,
            mode: AutonomyMode::AutoApprove,
        };
        let (cmd_tx, cmd_rx) = async_channel::bounded(16);
        let (evt_tx, evt_rx) = async_channel::bounded(8192);
        let handle = spawn_engine(config, cmd_rx, evt_tx).expect("spawn engine");
        let _ = cmd_tx
            .send(Command::Submit {
                text: "Lee nota.txt con read_file. Después crea copia.txt con write_file y el texto exacto HOLA MUNDO DESDE KITSUNE (solo esa frase, sin comillas). Luego ejecuta blood_verify con lang=rust y mode=check y responde en una frase indicando el archivo creado.".to_string(),
                mode: AutonomyMode::AutoApprove,
                agent_mode: AgentMode::Build,
                model: "nvidia/nemotron-3.5-lightning-30b-a3b".to_string(),
                attachments: Vec::new(),
            })
            .await;

        let mut final_text = String::new();
        let mut reasoning_chars = 0usize;
        let mut tools: Vec<(String, bool)> = Vec::new();
        let mut tool_names: HashMap<String, String> = HashMap::new();
        let mut stop_reason: Option<StopReason> = None;
        let mut telemetry: Option<UsageTelemetry> = None;
        let mut errors: Vec<String> = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(500), evt_rx.recv()).await {
                Ok(Ok(AgentEvent::TurnStarted)) => {
                    eprintln!("[live] turno iniciado");
                }
                Ok(Ok(AgentEvent::StepStarted { iteration, .. })) => {
                    eprintln!("[live] paso {iteration}");
                    final_text.clear();
                }
                Ok(Ok(AgentEvent::ReasoningDelta { delta, .. })) => {
                    reasoning_chars += delta.chars().count();
                }
                Ok(Ok(AgentEvent::TextDelta { delta, .. })) => {
                    final_text.push_str(&delta);
                }
                Ok(Ok(AgentEvent::ToolStarted {
                    call_id,
                    tool,
                    cmd_preview,
                    ..
                })) => {
                    eprintln!("[live] tool→ {tool}: {cmd_preview}");
                    tool_names.insert(call_id, tool);
                }
                Ok(Ok(AgentEvent::ToolFinished {
                    call_id,
                    status,
                    duration_us,
                    tokens_before,
                    tokens_after,
                    output,
                    ..
                })) => {
                    let tool = tool_names.remove(&call_id).unwrap_or_else(|| "?".into());
                    eprintln!(
                        "[live] tool← {tool} status={status:?} dur={}µs tokens={}→{} out={}",
                        duration_us as f64 / 1000.0,
                        tokens_before,
                        tokens_after,
                        output
                            .lines()
                            .next()
                            .unwrap_or("")
                            .chars()
                            .take(100)
                            .collect::<String>()
                    );
                    tools.push((tool, status == ToolStatus::Ok));
                }
                Ok(Ok(AgentEvent::Usage { telemetry: t })) => {
                    telemetry = Some(t);
                }
                Ok(Ok(AgentEvent::Notice { text, is_error })) => {
                    eprintln!("[live] aviso (error={is_error}): {text}");
                    if is_error {
                        errors.push(text);
                    }
                }
                Ok(Ok(AgentEvent::Compaction {
                    before_tokens,
                    after_tokens,
                    ..
                })) => {
                    eprintln!("[live] compactación {before_tokens}→{after_tokens}");
                }
                Ok(Ok(AgentEvent::TurnFinished {
                    stop_reason: sr,
                    iterations,
                    verified,
                    error,
                    ..
                })) => {
                    eprintln!(
                        "[live] fin: {sr:?} iteraciones={iterations} verified={verified} error={error:?}"
                    );
                    stop_reason = Some(sr);
                    break;
                }
                Ok(Ok(_)) => {}
                Ok(Err(_)) => break,
                Err(_) => {}
            }
        }
        let copia = std::fs::read_to_string(dir.join("copia.txt")).unwrap_or_default();
        eprintln!("[live] respuesta final: {}", final_text.trim());
        eprintln!("[live] reasoning_chars={reasoning_chars} tools={tools:?}");
        if let Some(t) = &telemetry {
            eprintln!(
                "[live] telemetría: tps={:.1} ttft={:?}ms prompt={} completion={} cache_read={} contexto={}/{} coste=${:.6}",
                t.tps,
                t.ttft_ms,
                t.prompt_tokens,
                t.completion_tokens,
                t.cache_read_tokens,
                t.context_tokens,
                t.context_window,
                t.session_cost_usd
            );
        }
        assert_eq!(
            stop_reason,
            Some(StopReason::Completed),
            "errores: {errors:?}"
        );
        assert!(!final_text.trim().is_empty(), "sin respuesta final");
        assert!(reasoning_chars > 0, "sin razonamiento en streaming");
        assert!(
            tools.iter().any(|(t, ok)| t == "read_file" && *ok),
            "read_file no se ejecutó: {tools:?}"
        );
        assert!(
            tools.iter().any(|(t, ok)| t == "write_file" && *ok),
            "write_file no se ejecutó: {tools:?}"
        );
        assert!(
            tools.iter().any(|(t, ok)| t == "blood_verify" && *ok),
            "blood_verify no se ejecutó en verde: {tools:?}"
        );
        assert_eq!(copia.trim(), "HOLA MUNDO DESDE KITSUNE");
        assert!(
            final_text.to_lowercase().contains("copia.txt"),
            "la respuesta debe mencionar copia.txt: {final_text}"
        );
        if let Some(t) = &telemetry {
            assert!(
                t.prompt_tokens > 0 && t.completion_tokens > 0,
                "telemetría sin tokens"
            );
        }
        drop(cmd_tx);
        let _ = handle.await;
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn compact_context_sin_historial_eliminable_no_llama_al_modelo_ni_emite_eventos() {
        let dir = std::env::temp_dir().join(format!(
            "kitsune-engine-compact-noop-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let config = EngineConfig {
            workspace: dir.clone(),
            state_dir: dir.join("state"),
            models: crate::agent::models::build_catalog(),
            selected_model: 0,
            mode: AutonomyMode::AutoApprove,
        };
        let mut rt = SessionRuntime::new(config, LlmClient::new().expect("cliente"));
        // Historial corto: cabe de sobra en keep_recent_budget().
        rt.context.messages = vec![
            Message::user("objetivo"),
            Message::assistant("respuesta", None, vec![]),
            Message::user("otra petición"),
            Message::assistant("otra respuesta", None, vec![]),
        ];
        let (evt_tx, evt_rx) = async_channel::bounded(16);
        let control = TurnControl::new();
        let tools_tokens = registry::tools_token_estimate(false);
        let compacted = compact_context(&mut rt, 1, &control, &evt_tx, tools_tokens, None).await;
        assert!(
            !compacted,
            "no debe compactar si todo cabe en el presupuesto"
        );
        assert!(
            evt_rx.try_recv().is_err(),
            "no debe emitir Compaction ni Notice en modo automático"
        );
        assert_eq!(rt.context.messages.len(), 4, "no debe mutar el historial");
        assert_eq!(rt.session_cost_usd, 0.0, "no debe haber coste de resumen");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn reset_session_aborta_y_limpia_tarea_repo_map_en_vuelo() {
        let dir =
            std::env::temp_dir().join(format!("kitsune-engine-reset-abort-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let config = EngineConfig {
            workspace: dir.clone(),
            state_dir: dir.join("state"),
            models: crate::agent::models::build_catalog(),
            selected_model: 0,
            mode: AutonomyMode::AutoApprove,
        };
        let mut rt = SessionRuntime::new(config, LlmClient::new().expect("cliente"));
        // Tarea en vuelo que nunca termina por sí sola (tipo del campo).
        let handle = tokio::spawn(async move {
            futures::future::pending::<()>().await;
            None::<String>
        });
        rt.repo_map_task = Some(handle);
        assert!(rt.repo_map_task.is_some());
        rt.reset_session("nueva sesión");
        assert!(
            rt.repo_map_task.is_none(),
            "reset_session debe abortar y limpiar la tarea de blood_map"
        );
        // `NewSession` y `RestoreSession` pasan por `reset_session`, por lo que
        // ambas quedan protegidas sin lógica duplicada.
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ensure_repo_map_reaplica_mapa_despues_de_que_load_rules_lo_limpia() {
        let dir = std::env::temp_dir().join(format!(
            "kitsune-engine-ensure-repo-map-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let config = EngineConfig {
            workspace: dir.clone(),
            state_dir: dir.join("state"),
            models: crate::agent::models::build_catalog(),
            selected_model: 0,
            mode: AutonomyMode::AutoApprove,
        };
        let mut rt = SessionRuntime::new(config, LlmClient::new().expect("cliente"));
        // Caché válida para este workspace y mapa ya aplicado al contexto.
        rt.repo_map_cache
            .lock()
            .await
            .replace((rt.workspace.clone(), "mapa cacheado del repositorio".into()));
        rt.context.set_repo_map("mapa cacheado del repositorio");
        rt.repo_map_loaded = true; // simula un mapa ya cargado antes de load_rules()
        assert!(rt.repo_map_loaded);
        assert!(rt.context.repo_map_tokens > 0);
        // `load_rules()` reconstruye project_context sin el mapa (tokens a cero)
        // pero no toca `repo_map_loaded`.
        rt.context.load_rules();
        assert_eq!(
            rt.context.repo_map_tokens, 0,
            "load_rules reseta el mapa del repositorio"
        );
        assert!(
            rt.repo_map_loaded,
            "el flag no se autocorrige solo tras load_rules"
        );
        // `ensure_repo_map` debe re-aplicar el mapa desde la caché a pesar del
        // flag, y volver a marcarlo cargado.
        rt.ensure_repo_map().await;
        assert!(
            rt.context.repo_map_tokens > 0,
            "el mapa debe reaplicarse desde la caché"
        );
        assert!(rt.repo_map_loaded);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn mcp_ready_no_se_marca_al_lanzar_solo_al_completar_refresco() {
        let dir =
            std::env::temp_dir().join(format!("kitsune-engine-mcp-ready-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let config = EngineConfig {
            workspace: dir.clone(),
            state_dir: dir.join("state"),
            models: catalog_with_mock(),
            selected_model: 0,
            mode: AutonomyMode::AutoApprove,
        };
        let mut rt = SessionRuntime::new(config, LlmClient::new().expect("cliente"));
        assert!(!rt.mcp_ready.load(Ordering::Relaxed));
        let (evt_tx, _evt_rx) = async_channel::bounded(4);
        spawn_mcp_refresh(&mut rt, &evt_tx);
        // Justo después de lanzar el refresco asíncrono, el flag aún no debe
        // estar true (se marca al completar, no antes).
        assert!(
            !rt.mcp_ready.load(Ordering::Relaxed),
            "no marcar MCP listo antes de que el refresco termine"
        );
        // Esperar a que la tarea del refresco ponga el flag.
        let mut listo = false;
        for _ in 0..2000 {
            if rt.mcp_ready.load(Ordering::Relaxed) {
                listo = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(
            listo,
            "mcp_ready debe marcarse tras completar el refresco con éxito"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn credenciales_por_proveedor_y_rol_subagente() {
        let dir = std::env::temp_dir().join(format!("kitsune-engine-creds-{}", std::process::id()));
        let models = crate::agent::models::build_catalog();
        let gpt = models
            .iter()
            .find(|m| m.id == "gpt-4o-mini")
            .cloned()
            .expect("gpt-4o-mini en catálogo");
        let gpt_idx = models.iter().position(|m| m.id == gpt.id).unwrap_or(0);
        let config = EngineConfig {
            workspace: dir.clone(),
            state_dir: dir.join("state"),
            models: models.clone(),
            selected_model: gpt_idx,
            mode: AutonomyMode::Ask,
        };
        let mut rt = SessionRuntime::new(config, LlmClient::new().expect("cliente HTTP"));
        rt.provider_credentials = vec![ProviderCredential {
            env: "OPENAI_API_KEY".into(),
            label: "OpenAI".into(),
            key: "sk-sesion".into(),
            base_url: "https://proxy.example/v1".into(),
        }];
        let resolved = rt
            .resolve_model(&gpt)
            .expect("la credencial del proveedor debe resolver el modelo");
        assert_eq!(resolved.api_key, "sk-sesion");
        assert_eq!(resolved.base_url, "https://proxy.example/v1");
        assert!(rt.has_credentials_for(&gpt));

        // Explícito con credencial válida (OpenAI) se respeta.
        rt.subagent_model = Some("gpt-4o-mini".into());
        assert_eq!(
            rt.pick_subagent_model().map(|m| m.id),
            Some("gpt-4o-mini".to_string())
        );
        // Sin modelo explícito, el perfil elige un modelo de proveedor activo (nunca mock).
        rt.subagent_model = None;
        for profile in crate::agent::roles::SubagentProfile::ALL {
            rt.subagent_profile = profile;
            let picked = rt
                .pick_subagent_model()
                .expect("debe haber un modelo con proveedor activo");
            assert!(
                !picked.is_mock(),
                "perfil {:?} no debe elegir mock",
                profile
            );
            assert!(
                picked.provider_label == "OpenAI" || picked.has_key(),
                "perfil {:?} eligió un proveedor sin API activa: {}",
                profile,
                picked.provider_label
            );
        }
        // Con un catálogo limitado a OpenAI + mock, el auto solo elige OpenAI.
        let mut openai_only: Vec<ModelSpec> = vec![crate::agent::models::test_mock_model()];
        openai_only.extend(
            models
                .iter()
                .filter(|m| m.provider_label == "OpenAI")
                .cloned(),
        );
        let gpt_idx = openai_only
            .iter()
            .position(|m| m.id == "gpt-4o-mini")
            .unwrap_or(0);
        rt.models = openai_only;
        rt.selected_model = gpt_idx;
        for profile in crate::agent::roles::SubagentProfile::ALL {
            rt.subagent_profile = profile;
            let picked = rt.pick_subagent_model().expect("modelo OpenAI activo");
            assert_eq!(picked.provider_label, "OpenAI");
            assert!(!picked.is_mock());
        }
        rt.subagent_profile = crate::agent::roles::SubagentProfile::Fast;
        rt.disabled_tools = vec!["exec_shell".into()];
        assert!(rt.disabled_tools.iter().any(|t| t == "exec_shell"));
    }

    #[test]
    fn proveedor_desactivado_rechaza_resolve_y_no_cae_al_entorno() {
        let dir =
            std::env::temp_dir().join(format!("kitsune-engine-disabled-{}", std::process::id()));
        let env_name: &'static str =
            Box::leak(format!("KITSUNE_TEST_DISABLED_ENV_{}", std::process::id()).into_boxed_str());
        // SAFETY: variable única de este proceso usada solo por este test.
        unsafe { std::env::set_var(env_name, "sk-entorno-deshabilitado-123456") };

        let mut model = crate::agent::models::test_mock_model();
        model.kind = crate::agent::models::ProviderKind::OpenAiCompatible;
        model.id = "disabled-test-model".into();
        model.display = "Disabled Test".into();
        model.provider_label = "Proveedor Desactivado".into();
        model.key_env = env_name;
        model.base_url_env = "KITSUNE_TEST_DISABLED_URL";
        model.default_base_url = "https://disabled.example/v1".into();

        let config = EngineConfig {
            workspace: dir.clone(),
            state_dir: dir.join("state"),
            models: vec![model.clone()],
            selected_model: 0,
            mode: AutonomyMode::Ask,
        };
        let mut rt = SessionRuntime::new(config, LlmClient::new().expect("cliente"));

        // Activo: resuelve con la variable de entorno y el proveedor cuenta como válido.
        let resolved = rt.resolve_model(&model).expect("entorno activo resuelve");
        assert_eq!(resolved.api_key, "sk-entorno-deshabilitado-123456");
        assert!(rt.has_credentials_for(&model));
        assert_eq!(
            rt.pick_subagent_model().map(|m| m.id),
            Some(model.id.clone())
        );
        assert!(summary_model(&rt).is_some());

        // Con credencial de sesión tampoco debe usarse si está desactivado.
        rt.provider_credentials = vec![ProviderCredential {
            env: env_name.into(),
            label: "Proveedor Desactivado".into(),
            key: "sk-sesion-deshabilitada".into(),
            base_url: String::new(),
        }];

        // Desactivado por variable de entorno: error explícito (sin fallback al entorno).
        rt.disabled_providers = vec![env_name.to_string()];
        let err = rt
            .resolve_model(&model)
            .expect_err("un proveedor desactivado no debe resolver");
        assert!(err.contains("Proveedor desactivado"), "error: {err}");
        assert!(!rt.has_credentials_for(&model));
        assert!(rt.pick_subagent_model().is_none());
        assert!(
            summary_model(&rt).is_none(),
            "sin proveedor activo no debe haber resumen LLM"
        );

        // Desactivado por etiqueta (sin distinguir mayúsculas) y con key de sesión vacía/llena.
        rt.disabled_providers = vec!["proveedor desactivado".to_string()];
        assert!(rt.resolve_model(&model).is_err());
        assert!(!rt.has_credentials_for(&model));
        rt.provider_credentials.clear();
        assert!(rt.resolve_model(&model).is_err());
        assert!(!rt.has_credentials_for(&model));

        // SAFETY: limpieza de la variable única del test.
        unsafe { std::env::remove_var(env_name) };
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn set_models_vacio_limpia_catalogo_y_submit_no_inicia_turno() {
        let dir = std::env::temp_dir().join(format!(
            "kitsune-engine-empty-catalog-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let config = EngineConfig {
            workspace: dir.clone(),
            state_dir: dir.join("state"),
            models: catalog_with_mock(),
            selected_model: 0,
            mode: AutonomyMode::AutoApprove,
        };
        let (cmd_tx, cmd_rx) = async_channel::bounded(16);
        let (evt_tx, evt_rx) = async_channel::bounded(256);
        let handle = spawn_engine(config, cmd_rx, evt_tx).expect("spawn engine");
        let _ = cmd_tx
            .send(Command::SetModels {
                models: Vec::new(),
                selected_model: String::new(),
            })
            .await;
        let _ = cmd_tx
            .send(Command::Submit {
                text: "hola".to_string(),
                mode: AutonomyMode::AutoApprove,
                agent_mode: AgentMode::Build,
                model: "kitsune-mock".to_string(),
                attachments: Vec::new(),
            })
            .await;

        let mut notice_error: Option<String> = None;
        let mut finished: Option<(u64, StopReason, Option<String>)> = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while tokio::time::Instant::now() < deadline && finished.is_none() {
            match tokio::time::timeout(Duration::from_millis(300), evt_rx.recv()).await {
                Ok(Ok(AgentEvent::Notice { text, is_error })) if is_error => {
                    notice_error = Some(text);
                }
                Ok(Ok(AgentEvent::TurnFinished {
                    turn_id,
                    stop_reason,
                    error,
                    ..
                })) => {
                    finished = Some((turn_id, stop_reason, error));
                }
                Ok(Ok(AgentEvent::TurnStarted)) | Ok(Ok(AgentEvent::StepStarted { .. })) => {
                    panic!("no debe iniciarse un turno sin catálogo de modelos");
                }
                Ok(Ok(_)) => {}
                Ok(Err(_)) => break,
                Err(_) => {}
            }
        }
        let (turn_id, stop_reason, error) = finished.expect("TurnFinished tras Submit sin modelos");
        assert_eq!(turn_id, 0);
        assert_eq!(stop_reason, StopReason::Cancelled);
        assert!(error.is_some());
        let notice = notice_error.expect("Notice de error por falta de modelos");
        assert!(
            notice.contains("No hay ningún modelo disponible"),
            "aviso inesperado: {notice}"
        );

        // SetModel con un id desconocido limpia la selección y Submit tampoco inicia turno.
        let _ = cmd_tx
            .send(Command::SetModels {
                models: vec![crate::agent::models::test_mock_model()],
                selected_model: "no-existe".to_string(),
            })
            .await;
        // SetModels no vacío con id no encontrado selecciona el índice 0; SetModel
        // desconocido posterior limpia la selección.
        let _ = cmd_tx
            .send(Command::SetModel {
                model: "no-existe".to_string(),
            })
            .await;
        let _ = cmd_tx
            .send(Command::Submit {
                text: "otra vez".to_string(),
                mode: AutonomyMode::AutoApprove,
                agent_mode: AgentMode::Build,
                model: "no-existe".to_string(),
                attachments: Vec::new(),
            })
            .await;
        let mut finished_again = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while tokio::time::Instant::now() < deadline && !finished_again {
            match tokio::time::timeout(Duration::from_millis(300), evt_rx.recv()).await {
                Ok(Ok(AgentEvent::TurnFinished { turn_id, .. })) => {
                    assert_eq!(turn_id, 0);
                    finished_again = true;
                }
                Ok(Ok(AgentEvent::TurnStarted)) => {
                    panic!("un SetModel desconocido no debe reutilizar un modelo obsoleto");
                }
                Ok(Ok(_)) => {}
                Ok(Err(_)) => break,
                Err(_) => {}
            }
        }
        assert!(finished_again, "debe responder con TurnFinished de error");

        drop(cmd_tx);
        let _ = handle.await;
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn parse_subtasks_interpreta_agent_global_y_por_tarea() {
        let args = json!({
            "agent": "general",
            "tasks": [
                {"goal": "Revisa A"},
                {"goal": "Revisa B", "agent": "tester"},
                {"goal": "Revisa C", "role": "explorer"},
                {"goal": "Revisa D", "agent": "desconocido"}
            ]
        });
        let tasks = parse_subtasks(&args);
        assert_eq!(tasks.len(), 4);
        assert_eq!(tasks[0].role, SubagentRole::General);
        assert_eq!(tasks[1].role, SubagentRole::Tester);
        assert_eq!(tasks[2].role, SubagentRole::Explorer);
        // Un valor desconocido no pisa el rol global válido de la llamada.
        assert_eq!(tasks[3].role, SubagentRole::General);

        // Sin rol explícito: Explorer por defecto; el de la tarea (válido) gana.
        let no_role = json!({"tasks": [{"goal": "X"}, {"goal": "Y", "role": "tester"}]});
        let tasks = parse_subtasks(&no_role);
        assert_eq!(tasks[0].role, SubagentRole::Explorer);
        assert_eq!(tasks[1].role, SubagentRole::Tester);

        // Rol global vía alias `role`; un rol global desconocido cae a Explorer.
        let top = json!({"role": "tester", "tasks": [{"goal": "X"}]});
        assert_eq!(parse_subtasks(&top)[0].role, SubagentRole::Tester);
        let unknown = json!({"agent": "alien", "tasks": [{"goal": "X", "agent": "nope"}]});
        assert_eq!(parse_subtasks(&unknown)[0].role, SubagentRole::Explorer);
        // Tarea única sin `tasks`: hereda el rol global.
        let single = json!({"goal": "Explora", "agent": "general"});
        assert_eq!(parse_subtasks(&single)[0].role, SubagentRole::General);
    }

    #[test]
    fn spawn_subagent_no_va_al_lote_paralelo_de_lectura() {
        assert!(is_parallel_read_tool("read_file"));
        assert!(is_parallel_read_tool("blood_map"));
        assert!(is_parallel_read_tool("blood_grep"));
        // Es ReadOnly para la política, pero tiene su flujo especial.
        assert!(registry::is_read_only("spawn_subagent"));
        assert!(!is_parallel_read_tool("spawn_subagent"));
        // `question` también es ReadOnly interactivo: nunca al lote paralelo.
        assert!(registry::is_read_only("question"));
        assert!(!is_parallel_read_tool("question"));
        assert!(!is_parallel_read_tool("edit_file"));
        assert!(!is_parallel_read_tool("create_project"));
        assert!(!is_parallel_read_tool("exec_shell"));
        // Las herramientas MCP son secuenciales (nunca al lote paralelo).
        assert!(!is_parallel_read_tool("mcp__x__y"));
        assert!(!is_parallel_read_tool("mcp__demo__read"));
    }

    #[test]
    fn disabled_tools_de_subagente_combina_rol_y_ajustes() {
        // Ningún rol (ni en PLAN) debe quedarse sin acceso a internet.
        for role in SubagentRole::ALL {
            for plan in [false, true] {
                let disabled = subagent_disabled_tools(role, plan, &[]);
                for web in ["web_search", "web_fetch"] {
                    assert!(
                        role.tool_allowed(web, plan),
                        "{role:?} (PLAN={plan}) debe permitir {web}"
                    );
                    assert!(
                        !disabled.iter().any(|name| name == web),
                        "{role:?} (PLAN={plan}) no debe deshabilitar {web}"
                    );
                }
            }
        }
        let rt_disabled = vec![
            "exec_shell".to_string(),
            "skill".to_string(),
            "exec_shell".to_string(),
        ];
        let explorer = subagent_disabled_tools(SubagentRole::Explorer, false, &rt_disabled);
        assert!(explorer.iter().any(|name| name == "edit_file"));
        assert!(explorer.iter().any(|name| name == "write_file"));
        assert!(explorer.iter().any(|name| name == "create_project"));
        assert!(explorer.iter().any(|name| name == "exec_shell"));
        assert!(explorer.iter().any(|name| name == "skill"));
        assert!(!explorer.iter().any(|name| name == "read_file"));
        assert_eq!(
            explorer
                .iter()
                .filter(|name| name.as_str() == "exec_shell")
                .count(),
            1,
            "las herramientas repetidas no deben duplicarse"
        );

        let general = subagent_disabled_tools(SubagentRole::General, false, &[]);
        assert!(!general.iter().any(|name| name == "edit_file"));
        assert!(!general.iter().any(|name| name == "create_project"));
        assert!(!general.iter().any(|name| name == "exec_shell"));
        assert!(general.iter().any(|name| name == "spawn_subagent"));
        assert!(general.iter().any(|name| name == "question"));

        let general_plan = subagent_disabled_tools(SubagentRole::General, true, &[]);
        assert!(general_plan.iter().any(|name| name == "edit_file"));
        assert!(general_plan.iter().any(|name| name == "create_project"));
        assert!(general_plan.iter().any(|name| name == "exec_shell"));
        assert!(!general_plan.iter().any(|name| name == "read_file"));
    }

    #[test]
    fn record_tool_usage_dedup_y_tope_de_archivos() {
        let mut tools = Vec::new();
        let mut files = Vec::new();
        record_tool_usage(
            &mut tools,
            &mut files,
            "read_file",
            &json!({"path": "a.rs"}),
        );
        record_tool_usage(
            &mut tools,
            &mut files,
            "read_file",
            &json!({"path": "b.rs"}),
        );
        record_tool_usage(
            &mut tools,
            &mut files,
            "edit_file",
            &json!({"path": "src/a.rs"}),
        );
        record_tool_usage(
            &mut tools,
            &mut files,
            "edit_file",
            &json!({"path": "src/a.rs"}),
        );
        record_tool_usage(
            &mut tools,
            &mut files,
            "skill",
            &json!({"action": "load", "name": "x"}),
        );
        assert_eq!(tools, vec!["read_file", "edit_file", "skill"]);
        assert_eq!(files, vec!["src/a.rs"]);
        for i in 0..40 {
            let path = format!("src/file{i}.rs");
            record_tool_usage(&mut tools, &mut files, "write_file", &json!({"path": path}));
        }
        assert_eq!(files.len(), 30, "files_touched se limita a 30 rutas");
        assert_eq!(files[0], "src/a.rs");
    }

    #[tokio::test]
    async fn reload_workspace_context_emite_skills_y_context_usage() {
        let dir =
            std::env::temp_dir().join(format!("kitsune-engine-reload-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(dir.join(".kitsune").join("rules"));
        let _ = std::fs::write(dir.join("AGENTS.md"), "Regla inicial.");
        let config = EngineConfig {
            workspace: dir.clone(),
            state_dir: dir.join("state"),
            models: catalog_with_mock(),
            selected_model: 0,
            mode: AutonomyMode::AutoApprove,
        };
        let (cmd_tx, cmd_rx) = async_channel::bounded(16);
        let (evt_tx, evt_rx) = async_channel::bounded(256);
        let handle = spawn_engine(config, cmd_rx, evt_tx).expect("spawn engine");
        let _ = std::fs::write(
            dir.join(".kitsune").join("rules").join("extra.md"),
            "Regla extra recargada.",
        );
        let _ = cmd_tx.send(Command::ReloadWorkspaceContext).await;
        let mut files_ok = false;
        let mut usage_ok = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while tokio::time::Instant::now() < deadline && !(files_ok && usage_ok) {
            match tokio::time::timeout(Duration::from_millis(300), evt_rx.recv()).await {
                Ok(Ok(AgentEvent::SkillsLoaded { files })) => {
                    files_ok = files.iter().any(|f| f == "AGENTS.md")
                        && files.iter().any(|f| f.contains("extra.md"));
                }
                Ok(Ok(AgentEvent::ContextUsage { breakdown })) => {
                    usage_ok = breakdown.rules_tokens > 0;
                }
                Ok(Ok(_)) => {}
                _ => {}
            }
        }
        assert!(
            files_ok,
            "ReloadWorkspaceContext debe emitir SkillsLoaded con los archivos actuales"
        );
        assert!(
            usage_ok,
            "ReloadWorkspaceContext debe emitir ContextUsage con reglas cargadas"
        );
        drop(cmd_tx);
        let _ = handle.await;
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn ventana_desconocida_no_se_inventa_en_telemetria() {
        assert_eq!(effective_context_window(0), 128_000);
        assert_eq!(effective_context_window(1), 16_000);
        assert_eq!(effective_context_window(200_000), 200_000);
        let dir =
            std::env::temp_dir().join(format!("kitsune-engine-window-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let mut model = crate::agent::models::test_mock_model();
        model.context_window = 0;
        let config = EngineConfig {
            workspace: dir.clone(),
            state_dir: dir.join("state"),
            models: vec![model],
            selected_model: 0,
            mode: AutonomyMode::AutoApprove,
        };
        let rt = SessionRuntime::new(config, LlmClient::new().expect("cliente"));
        assert_eq!(
            rt.context.window, 128_000,
            "el presupuesto interno usa un respaldo cuando la ventana es desconocida"
        );
        let telem = rt.telemetry(
            None,
            0.0,
            &TokenUsage::default(),
            0.0,
            rt.active_model().map(|m| m.context_window).unwrap_or(0),
        );
        assert_eq!(
            telem.context_window, 0,
            "la telemetría debe conservar 0 = ventana desconocida"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn spawn_subagent_en_plan_fuerza_explorador_y_lo_indica() {
        let dir =
            std::env::temp_dir().join(format!("kitsune-subagent-plan-role-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(dir.join("src"));
        let _ = std::fs::write(dir.join("Cargo.toml"), "[package]\nname=\"x\"\n");
        let _ = std::fs::write(dir.join("src").join("lib.rs"), "pub fn hola() {}\n");
        let config = EngineConfig {
            workspace: dir.clone(),
            state_dir: dir.join("state"),
            models: catalog_with_mock(),
            selected_model: 0,
            mode: AutonomyMode::AutoApprove,
        };
        let mut rt = SessionRuntime::new(config, LlmClient::new().expect("cliente"));
        rt.agent_mode = AgentMode::Plan;
        let (evt_tx, evt_rx) = async_channel::bounded(256);
        let control = TurnControl::new();

        let args = json!({
            "agent": "general",
            "tasks": [{"goal": "Explora el módulo src", "path": "src"}]
        });
        let call = ParsedCall {
            id: "sub_plan".to_string(),
            name: "spawn_subagent".to_string(),
            raw_args: args.to_string(),
            args: Some(args.clone()),
            parse_error: None,
        };
        let (exec, _cost) = run_spawn_subagent(&rt, &call, &args, 1, &evt_tx, &control).await;
        assert!(
            !exec.is_error,
            "subagente en PLAN no debe fallar: {}",
            exec.compressed.text
        );
        let mut preview = String::new();
        while let Ok(ev) = evt_rx.try_recv() {
            if let AgentEvent::ToolStarted {
                tool, cmd_preview, ..
            } = ev
                && tool == "spawn_subagent"
            {
                preview = cmd_preview;
            }
        }
        assert!(
            preview.contains("Explorador"),
            "PLAN debe forzar Explorador en el preview: {preview}"
        );
        assert!(
            preview.contains("PLAN fuerza solo lectura"),
            "el preview debe dejar constancia del forzado en PLAN: {preview}"
        );
        assert!(
            !preview.contains("General"),
            "PLAN no debe mostrar el rol General: {preview}"
        );
        assert!(
            exec.compressed.text.contains("PLAN fuerza solo lectura"),
            "la salida consolidada debe indicar el forzado: {}",
            exec.compressed.text
        );

        // En BUILD se respeta el rol pedido (Tester) sin nota de forzado.
        rt.agent_mode = AgentMode::Build;
        let args = json!({
            "agent": "tester",
            "tasks": [{"goal": "Verifica el paquete", "path": "src"}]
        });
        let call = ParsedCall {
            id: "sub_build".to_string(),
            name: "spawn_subagent".to_string(),
            raw_args: args.to_string(),
            args: Some(args.clone()),
            parse_error: None,
        };
        let (exec, _cost) = run_spawn_subagent(&rt, &call, &args, 2, &evt_tx, &control).await;
        assert!(!exec.is_error);
        let mut preview = String::new();
        while let Ok(ev) = evt_rx.try_recv() {
            if let AgentEvent::ToolStarted {
                tool, cmd_preview, ..
            } = ev
                && tool == "spawn_subagent"
            {
                preview = cmd_preview;
            }
        }
        assert!(
            preview.contains("Tester"),
            "BUILD debe mostrar el rol Tester en el preview: {preview}"
        );
        assert!(
            !preview.contains("PLAN fuerza solo lectura"),
            "BUILD no debe forzar el rol: {preview}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn parse_question_normaliza_header_opciones_y_limites() {
        let (header, question, options) = parse_question(&json!({
            "options": [
                {"label": "  "},
                {"label": " Opción A ", "description": " Rápida "},
                "texto suelto",
                {"label": "Opción B"}
            ]
        }));
        assert_eq!(header, "Pregunta");
        assert!(question.starts_with("¿Puedes aclarar"));
        assert_eq!(options.len(), 2);
        assert_eq!(options[0].label, "Opción A");
        assert_eq!(options[0].description, "Rápida");
        assert_eq!(options[1].label, "Opción B");
        assert_eq!(options[1].description, "");

        let many = json!({
            "header": "  Alcance  ",
            "question": " ¿Hasta dónde? ",
            "options": (0..9).map(|i| json!({"label": format!("L{i}")})).collect::<Vec<_>>()
        });
        let (header, question, options) = parse_question(&many);
        assert_eq!(header, "Alcance");
        assert_eq!(question, "¿Hasta dónde?");
        assert_eq!(options.len(), 6, "se limita a 6 opciones");
    }

    #[tokio::test]
    async fn ask_question_emite_eventos_y_recibe_respuesta() {
        let (evt_tx, evt_rx) = async_channel::bounded(32);
        let control = TurnControl::new();
        let ask_control = control.clone();
        let task = tokio::spawn(async move {
            ask_question(
                &ask_control,
                &evt_tx,
                "Alcance".into(),
                "¿Qué prefieres?".into(),
                vec![QuestionOption {
                    label: "A".into(),
                    description: "Rápida".into(),
                }],
            )
            .await
        });
        let id = loop {
            match evt_rx.recv().await {
                Ok(AgentEvent::QuestionRequested { request }) => {
                    assert_eq!(request.header, "Alcance");
                    assert_eq!(request.question, "¿Qué prefieres?");
                    assert_eq!(request.options.len(), 1);
                    break request.id;
                }
                Ok(_) => continue,
                Err(_) => panic!("canal cerrado antes de QuestionRequested"),
            }
        };
        // Un id inexistente no resuelve nada.
        assert!(!control.resolve_question(id + 100, "otra".into()));
        assert!(control.resolve_question(id, "Opción A".into()));
        let answer = task.await.expect("join de ask_question");
        assert_eq!(answer.as_deref(), Some("Opción A"));
        let resolved = loop {
            match evt_rx.recv().await {
                Ok(AgentEvent::QuestionResolved { request_id }) => break request_id,
                Ok(_) => continue,
                Err(_) => panic!("canal cerrado antes de QuestionResolved"),
            }
        };
        assert_eq!(resolved, id);
    }

    #[tokio::test]
    async fn ask_question_cancelada_devuelve_none_y_resuelve() {
        let (evt_tx, evt_rx) = async_channel::bounded(32);
        let control = TurnControl::new();
        let ask_control = control.clone();
        let task = tokio::spawn(async move {
            ask_question(
                &ask_control,
                &evt_tx,
                "Pregunta".into(),
                "¿Sigo?".into(),
                Vec::new(),
            )
            .await
        });
        let id = loop {
            match evt_rx.recv().await {
                Ok(AgentEvent::QuestionRequested { request }) => break request.id,
                Ok(_) => continue,
                Err(_) => panic!("canal cerrado antes de QuestionRequested"),
            }
        };
        control.cancel();
        let answer = task.await.expect("join de ask_question");
        assert!(answer.is_none());
        let resolved = loop {
            match evt_rx.recv().await {
                Ok(AgentEvent::QuestionResolved { request_id }) => break request_id,
                Ok(_) => continue,
                Err(_) => panic!("canal cerrado antes de QuestionResolved"),
            }
        };
        assert_eq!(resolved, id);
    }

    #[tokio::test]
    async fn run_question_emite_tool_y_devuelve_respuesta_del_usuario() {
        let dir =
            std::env::temp_dir().join(format!("kitsune-engine-question-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        let config = EngineConfig {
            workspace: dir.clone(),
            state_dir: dir.join("state"),
            models: catalog_with_mock(),
            selected_model: 0,
            mode: AutonomyMode::AutoApprove,
        };
        let rt = SessionRuntime::new(config, LlmClient::new().expect("cliente"));
        let (evt_tx, evt_rx) = async_channel::bounded(64);
        let control = TurnControl::new();
        let responder_control = control.clone();
        // Un único consumidor del canal: responde al `QuestionRequested` y
        // recolecta todos los eventos hasta `ToolFinished` para inspeccionarlos.
        let collector = tokio::spawn(async move {
            let mut events = Vec::new();
            while let Ok(event) = evt_rx.recv().await {
                if let AgentEvent::QuestionRequested { request } = &event {
                    assert!(
                        responder_control.resolve_question(request.id, "  Opción A  ".to_string())
                    );
                }
                let done = matches!(event, AgentEvent::ToolFinished { .. });
                events.push(event);
                if done {
                    break;
                }
            }
            events
        });
        let args = json!({
            "header": "Elegir",
            "question": "¿Qué ruta seguimos?",
            "options": [{"label": "Opción A", "description": "Directa"}]
        });
        let call = ParsedCall {
            id: "q1".to_string(),
            name: "question".to_string(),
            raw_args: args.to_string(),
            args: Some(args.clone()),
            parse_error: None,
        };
        let exec = run_question(&rt, &call, &args, 1, &evt_tx, &control).await;
        let events = collector.await.expect("join del colector");
        assert!(!exec.is_error);
        assert!(!exec.cancelled);
        assert!(
            exec.compressed.text.contains("Opción A"),
            "la salida debe incluir la respuesta: {}",
            exec.compressed.text
        );

        let mut started = false;
        let mut finished = false;
        let mut resolved = false;
        for event in events {
            match event {
                AgentEvent::ToolStarted {
                    tool, cmd_preview, ..
                } if tool == "question" => {
                    started = true;
                    assert!(cmd_preview.starts_with("question · "), "{cmd_preview}");
                }
                AgentEvent::ToolFinished {
                    call_id, status, ..
                } if call_id == "q1" => {
                    finished = status == ToolStatus::Ok;
                }
                AgentEvent::QuestionResolved { .. } => resolved = true,
                _ => {}
            }
        }
        assert!(started, "debe emitir ToolStarted de question");
        assert!(finished, "debe emitir ToolFinished Ok de question");
        assert!(resolved, "debe emitir QuestionResolved");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn plan_deshabilita_herramientas_mutantes_y_estima_menos_tokens() {
        let user = vec!["exec_shell".to_string()];
        let build = effective_disabled_tools(AgentMode::Build, &user);
        assert_eq!(build, user, "BUILD no añade bloqueos propios");
        let plan = effective_disabled_tools(AgentMode::Plan, &user);
        for tool in PLAN_DISABLED_TOOLS {
            assert!(
                plan.iter().any(|name| name.as_str() == *tool),
                "falta {tool} en {plan:?}"
            );
        }
        assert_eq!(
            plan.iter()
                .filter(|name| name.as_str() == "exec_shell")
                .count(),
            1,
            "sin duplicados con ajustes del usuario"
        );
        for allowed in [
            "blood_map",
            "blood_grep",
            "read_file",
            "question",
            "skill",
            "memory",
            "propose_learning",
        ] {
            assert!(
                !plan.iter().any(|name| name.as_str() == allowed),
                "{allowed} debe seguir disponible en PLAN"
            );
        }
        for name in &plan {
            assert!(
                registry::specs()
                    .iter()
                    .any(|spec| spec.name == name.as_str()),
                "herramienta desconocida: {name}"
            );
        }
        let base = registry::tools_token_estimate(false);
        let plan_est = registry::tools_token_estimate_for(false, &plan);
        assert!(
            plan_est < base,
            "PLAN debe estimar menos tokens de tools: {plan_est} vs {base}"
        );
        assert!(!PLAN_MODE_PROMPT.contains("write_file"));
        assert!(!PLAN_MODE_PROMPT.contains("edit_file"));
        assert!(!PLAN_MODE_PROMPT.contains("create_project"));
    }

    #[test]
    fn resumen_compacto_acota_historial_y_excluye_razonamiento() {
        let mut ctx = crate::agent::context::ContextManager::new(PathBuf::from("."), 128_000);
        let huge = "salida enorme de herramienta\n".repeat(2000);
        ctx.messages
            .push(Message::user("Objetivo inicial importante"));
        ctx.messages.push(Message::assistant(
            "Respuesta inicial",
            Some("razonamiento secreto que no debe aparecer ".repeat(300)),
            vec![ToolCall {
                id: "c0".into(),
                name: "read_file".into(),
                arguments: "{\"path\":\"src/lib.rs\"}".into(),
            }],
        ));
        ctx.messages
            .push(Message::tool_named("c0", "read_file", huge.clone()));
        for i in 0..40 {
            ctx.messages.push(Message::user(format!(
                "petición intermedia {i} {}",
                "x".repeat(500)
            )));
            ctx.messages.push(Message::assistant(
                format!("respuesta intermedia {i} {}", "y".repeat(500)),
                None,
                vec![],
            ));
            ctx.messages.push(Message::tool_named(
                format!("c{i}"),
                "exec_shell",
                huge.clone(),
            ));
        }
        ctx.messages
            .push(Message::user("Última petición del usuario"));
        ctx.messages.push(Message::assistant(
            "Estado final reciente del asistente",
            None,
            vec![],
        ));
        let input = build_summary_input(&ctx);
        assert!(input.contains("Objetivo inicial importante"));
        assert!(input.contains("Última petición del usuario"));
        assert!(input.contains("Estado final reciente del asistente"));
        assert!(!input.contains("razonamiento secreto que no debe aparecer"));
        assert!(input.contains("Pistas estructuradas"));
        assert!(input.contains("src/lib.rs"));
        assert!(
            input.chars().count() < 20_000,
            "entrada de resumen demasiado grande: {}",
            input.chars().count()
        );
    }

    fn test_exec(output: &str, is_error: bool, verify_passed: Option<bool>) -> ToolExecution {
        let bytes = output.len();
        ToolExecution {
            is_error,
            duration_us: 1,
            raw_bytes: bytes,
            compressed: crate::blood::compressor::CompressedOutput {
                text: output.to_string(),
                raw_bytes: bytes,
                compressed_bytes: bytes,
                tokens_before: 1,
                tokens_after: 1,
                artifact: None,
            },
            diff: None,
            verify_passed,
            cancelled: false,
            snapshot: None,
        }
    }

    fn parsed_shell_call(id: &str, command: &str) -> (ParsedCall, Value) {
        let args = json!({ "command": command });
        (
            ParsedCall {
                id: id.to_string(),
                name: "exec_shell".to_string(),
                raw_args: args.to_string(),
                args: Some(args.clone()),
                parse_error: None,
            },
            args,
        )
    }

    #[test]
    fn workspace_verify_kind_detecta_tipo_de_proyecto() {
        let base = std::env::temp_dir().join(format!(
            "kitsune-verify-kind-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&base);

        // Rust: Cargo.toml (aunque haya package.json o HTML).
        let rust = base.join("rust");
        let _ = std::fs::create_dir_all(&rust);
        let _ = std::fs::write(rust.join("Cargo.toml"), "[package]\nname=\"x\"\n");
        let _ = std::fs::write(rust.join("index.html"), "<html></html>");
        let _ = std::fs::write(rust.join("package.json"), "{}");
        assert_eq!(workspace_verify_kind(&rust), VerifyKind::Rust);

        // Blood: package.blood en la raíz o en blood/.
        let blood_root = base.join("blood_root");
        let _ = std::fs::create_dir_all(&blood_root);
        let _ = std::fs::write(blood_root.join("package.blood"), "x");
        assert_eq!(workspace_verify_kind(&blood_root), VerifyKind::Blood);

        let blood_sub = base.join("blood_sub");
        let _ = std::fs::create_dir_all(blood_sub.join("blood"));
        let _ = std::fs::write(blood_sub.join("blood").join("package.blood"), "x");
        assert_eq!(workspace_verify_kind(&blood_sub), VerifyKind::Blood);

        // Node: package.json.
        let node = base.join("node");
        let _ = std::fs::create_dir_all(&node);
        let _ = std::fs::write(node.join("package.json"), "{}");
        assert_eq!(workspace_verify_kind(&node), VerifyKind::Node);

        // Static: HTML/CSS/JS sin Cargo ni package.json.
        let static_root = base.join("static_root");
        let _ = std::fs::create_dir_all(static_root.join("css"));
        let _ = std::fs::create_dir_all(static_root.join("js"));
        let _ = std::fs::write(
            static_root.join("index.html"),
            "<html><body>hola</body></html>",
        );
        let _ = std::fs::write(static_root.join("css").join("style.css"), "body{}");
        let _ = std::fs::write(static_root.join("js").join("script.js"), "console.log(1)");
        assert_eq!(workspace_verify_kind(&static_root), VerifyKind::Static);

        // Static también si solo hay CSS/JS en subcarpetas comunes.
        let static_sub = base.join("static_sub");
        let _ = std::fs::create_dir_all(static_sub.join("css"));
        let _ = std::fs::write(static_sub.join("css").join("style.css"), "body{}");
        assert_eq!(workspace_verify_kind(&static_sub), VerifyKind::Static);

        // Generic: directorio vacío o solo archivos no reconocidos.
        let generic = base.join("generic");
        let _ = std::fs::create_dir_all(&generic);
        let _ = std::fs::write(generic.join("data.bin"), "x");
        assert_eq!(workspace_verify_kind(&generic), VerifyKind::Generic);

        // Las pistas de Static/Generic nunca ordenan ejecutar blood_verify/cargo.
        for kind in [VerifyKind::Static, VerifyKind::Generic] {
            let hint = verification_hint(kind).to_ascii_lowercase();
            assert!(!hint.contains("ejecuta blood_verify"), "{hint}");
            assert!(!hint.contains("cargo check"), "{hint}");
            assert!(!hint.contains("cargo test"), "{hint}");
        }
        // Rust/Blood sí guían a sus verificadores reales.
        assert!(verification_hint(VerifyKind::Rust).contains("cargo check"));
        assert!(verification_hint(VerifyKind::Blood).contains("lang=blood"));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn comandos_conocidos_y_marcadores_endurecidos() {
        for cmd in [
            "blood check",
            "blood test",
            "npm test",
            "npm run build",
            "pnpm run typecheck",
            "yarn lint",
            "node --check js/script.js",
            "node.exe --check app.js",
            "tsc --noEmit",
            "npx tsc --noEmit",
            "pytest -q",
            "python -m py_compile app.py",
            "go test ./...",
            "dotnet build",
            "php -l index.php",
            "ruby -c app.rb",
            "bun test",
            "cd app && npm run lint",
            "$ErrorActionPreference='Stop'; cargo test",
            "& \"C:\\Tools\\cargo.exe\" check",
        ] {
            assert!(
                is_known_verify_command(cmd),
                "`{cmd}` debería ser verificación conocida"
            );
        }
        for cmd in [
            "echo \"cargo check\"",
            "Write-Output \"blood test\"",
            "Get-Content notes.txt | Select-String \"cargo test\"",
            "grep \"cargo check\" log.txt",
            "cat run.sh",
            "@'\ncargo check\n'@\necho listo",
            "$x = \"cargo check\"",
        ] {
            assert!(
                !is_known_verify_command(cmd),
                "`{cmd}` no debería ser verificación conocida"
            );
        }
        assert!(has_verify_pass_marker(
            "ok\nverification_ok\n",
            "node validar.js"
        ));
        assert!(!has_verify_pass_marker(
            "verify_ok",
            "Get-Content verify_ok.txt"
        ));
        assert!(!has_verify_pass_marker(
            "verify_ok",
            "Write-Output \"verify_ok\""
        ));
        assert!(!has_verify_pass_marker("verificacion_verde", ""));
        let long = format!("{} verificacion_verde", "x".repeat(200));
        assert!(!has_verify_pass_marker(&long, "node validar.js"));
        let dirty_index = vec!["index.html".to_string()];
        assert!(!is_static_validation_command(
            "echo verify index.html",
            &dirty_index
        ));
        assert!(!is_static_validation_command(
            "echo validar index.html",
            &dirty_index
        ));
        assert!(is_static_validation_command(
            "Get-ChildItem *.html | Select-String '<body'",
            &dirty_index
        ));
    }

    #[test]
    fn call_result_from_exec_verificacion_por_tipo_de_proyecto() {
        // Rust/Blood: `echo ok`, `dir` o `ls` NO cuentan como verificación.
        for cmd in ["echo hola", "echo ok", "dir", "ls"] {
            let (call, args) = parsed_shell_call("r_noop", cmd);
            let exec = test_exec("ok", false, None);
            assert_eq!(
                call_result_from_exec(call, &args, &exec, VerifyKind::Rust, &[]).verify_passed,
                None,
                "Rust no debe aceptar `{cmd}` como verificación"
            );
            let (call, args) = parsed_shell_call("b_noop", cmd);
            assert_eq!(
                call_result_from_exec(call, &args, &exec, VerifyKind::Blood, &[]).verify_passed,
                None,
                "Blood no debe aceptar `{cmd}` como verificación"
            );
        }

        // Rust: falsos positivos con `echo`, lecturas o texto entrecomillado no cuentan.
        for cmd in [
            "echo \"cargo check\"",
            "echo cargo test",
            "Get-Content notes.txt | Select-String \"cargo test\"",
            "Write-Output \"cargo check\"",
            "\"cargo check\"",
            "@'\ncargo check\n'@",
        ] {
            let (call, args) = parsed_shell_call("r_fp", cmd);
            let exec = test_exec("cargo check", false, None);
            assert_eq!(
                call_result_from_exec(call, &args, &exec, VerifyKind::Rust, &[]).verify_passed,
                None,
                "Rust no debe aceptar `{cmd}` como verificación"
            );
        }

        // Rust: comandos conocidos en verde.
        for cmd in [
            "cargo check --workspace",
            "cargo test -p kitsune-desktop",
            "cargo clippy --all-targets",
            "cargo fmt -- --check",
            "cd crates && cargo test",
            "$ErrorActionPreference='Stop'; cargo check",
            "& cargo check",
        ] {
            let (call, args) = parsed_shell_call("r_ok", cmd);
            let exec = test_exec("Finished", false, None);
            assert_eq!(
                call_result_from_exec(call, &args, &exec, VerifyKind::Rust, &[]).verify_passed,
                Some(true),
                "`{cmd}` debe verificar en Rust"
            );
        }

        // Rust: un comando de verificación que falla no marca verde.
        let (call, args) = parsed_shell_call("r_fail", "cargo check");
        let exec = test_exec("error[E0425]", true, None);
        assert_eq!(
            call_result_from_exec(call, &args, &exec, VerifyKind::Rust, &[]).verify_passed,
            None
        );

        // Marcador explícito de salida en verde (cualquier tipo de proyecto).
        let (call, args) = parsed_shell_call("marker", "node validar.js");
        let exec = test_exec("Todo listo: VERIFICACION_VERDE", false, None);
        assert_eq!(
            call_result_from_exec(call, &args, &exec, VerifyKind::Rust, &[]).verify_passed,
            Some(true)
        );

        // Marcador fabricado o leído de un archivo: no cuenta como verificación.
        for (cmd, output) in [
            ("Write-Output \"VERIFICACION_VERDE\"", "VERIFICACION_VERDE"),
            ("echo VERIFICACION_VERDE", "VERIFICACION_VERDE"),
            ("Get-Content verify_ok.txt", "verify_ok"),
            (
                "Get-Content notes.txt | Select-String verify_ok",
                "verify_ok",
            ),
        ] {
            let (call, args) = parsed_shell_call("m_fp", cmd);
            let exec = test_exec(output, false, None);
            assert_eq!(
                call_result_from_exec(call, &args, &exec, VerifyKind::Rust, &[]).verify_passed,
                None,
                "`{cmd}` no debe verificar por marcador en la salida"
            );
        }

        // Static: validación real de archivos por PowerShell sobre un archivo sucio.
        let dirty_index = vec!["index.html".to_string()];
        let (call, args) = parsed_shell_call(
            "s_ok",
            "Test-Path index.html; Select-String -Path index.html -Pattern '<html'",
        );
        let exec = test_exec("True\nindex.html:1:<html lang=\"es\">", false, None);
        assert_eq!(
            call_result_from_exec(call, &args, &exec, VerifyKind::Static, &dirty_index)
                .verify_passed,
            Some(true)
        );

        // Static: variantes negativas con un archivo sucio (no deben contar).
        for (cmd, output) in [
            ("ls", "index.html"),
            ("dir", "index.html"),
            ("echo index.html", "index.html"),
            ("Test-Path otro.txt", "False"),
            ("echo hola", "hola"),
            ("echo verify index.html", "verify index.html"),
            ("echo validar index.html", "validar index.html"),
            ("Write-Output \"verify index.html\"", "verify index.html"),
            ("Write-Output \"validar index.html\"", "validar index.html"),
            ("echo \"Test-Path index.html\"", "Test-Path index.html"),
            (
                "Write-Output \"Select-String -Path index.html\"",
                "Select-String -Path index.html",
            ),
        ] {
            let (call, args) = parsed_shell_call("s_neg", cmd);
            let exec = test_exec(output, false, None);
            assert_eq!(
                call_result_from_exec(call, &args, &exec, VerifyKind::Static, &dirty_index)
                    .verify_passed,
                None,
                "Static no debe aceptar `{cmd}` como verificación de index.html"
            );
        }

        // Static: sin archivos sucios (o sin referencia a ellos) no valida.
        let (call, args) = parsed_shell_call("s_nodirty", "Test-Path index.html");
        let exec = test_exec("True", false, None);
        assert_eq!(
            call_result_from_exec(call, &args, &exec, VerifyKind::Static, &[]).verify_passed,
            None
        );

        // Static: `Test-Path index.html` con dirty ["index.html"] sí valida.
        let (call, args) = parsed_shell_call("s_path", "Test-Path index.html");
        let exec = test_exec("True", false, None);
        assert_eq!(
            call_result_from_exec(call, &args, &exec, VerifyKind::Static, &dirty_index)
                .verify_passed,
            Some(true)
        );

        // Static: wildcard de la extensión del archivo sucio cuenta.
        let (call, args) = parsed_shell_call(
            "s_wildcard",
            "Get-ChildItem *.html | Select-String \"<body\"",
        );
        let exec = test_exec("index.html:3:<body>", false, None);
        assert_eq!(
            call_result_from_exec(call, &args, &exec, VerifyKind::Static, &dirty_index)
                .verify_passed,
            Some(true)
        );

        // Static: ruta anidada en dirty; el comando puede usar el basename o la ruta.
        let dirty_nested = vec!["panaderia-web/index.html".to_string()];
        let (call, args) = parsed_shell_call("s_nested", "Test-Path index.html");
        let exec = test_exec("True", false, None);
        assert_eq!(
            call_result_from_exec(call, &args, &exec, VerifyKind::Static, &dirty_nested)
                .verify_passed,
            Some(true)
        );
        let (call, args) = parsed_shell_call("s_nested_full", "Test-Path panaderia-web/index.html");
        assert_eq!(
            call_result_from_exec(call, &args, &exec, VerifyKind::Static, &dirty_nested)
                .verify_passed,
            Some(true)
        );

        // Static: fallo de la validación no marca verde.
        let (call, args) = parsed_shell_call("s_fail", "Test-Path index.html");
        let exec = test_exec("False", true, None);
        assert_eq!(
            call_result_from_exec(call, &args, &exec, VerifyKind::Static, &dirty_index)
                .verify_passed,
            None
        );

        // Generic: validación de archivos con Get-Content/Select-String.
        let (call, args) =
            parsed_shell_call("g_ok", "Get-Content index.html | Select-String '<body'");
        let exec = test_exec("True", false, None);
        assert_eq!(
            call_result_from_exec(call, &args, &exec, VerifyKind::Generic, &dirty_index)
                .verify_passed,
            Some(true)
        );

        // Node: npm test / node --check cuentan sin necesidad de archivos sucios.
        for cmd in ["npm test", "npm run build", "node --check js/script.js"] {
            let (call, args) = parsed_shell_call("n_ok", cmd);
            let exec = test_exec("ok", false, None);
            assert_eq!(
                call_result_from_exec(call, &args, &exec, VerifyKind::Node, &[]).verify_passed,
                Some(true),
                "`{cmd}` debe verificar en Node"
            );
        }
        // Node también acepta validación de archivos sucios por shell.
        let (call, args) = parsed_shell_call("n_file", "Test-Path index.html");
        let exec = test_exec("True", false, None);
        assert_eq!(
            call_result_from_exec(call, &args, &exec, VerifyKind::Node, &dirty_index).verify_passed,
            Some(true)
        );

        // blood_verify conserva el resultado que devuelve el runner.
        let call = ParsedCall {
            id: "bv".to_string(),
            name: "blood_verify".to_string(),
            raw_args: "{}".to_string(),
            args: Some(json!({})),
            parse_error: None,
        };
        let exec = test_exec("ok", false, Some(true));
        let res = call_result_from_exec(call.clone(), &json!({}), &exec, VerifyKind::Static, &[]);
        assert_eq!(res.verify_passed, Some(true));
        let failed = test_exec("no hay Cargo.toml", true, Some(false));
        let res = call_result_from_exec(call, &json!({}), &failed, VerifyKind::Static, &[]);
        assert_eq!(res.verify_passed, Some(false));
    }

    #[test]
    fn evidencia_static_se_limpia_con_validacion_exec_shell() {
        // Simula el turno completo en un proyecto estático real:
        // write_file (dirty) → validación exec_shell → evidencia limpia → cierre.
        let dir = std::env::temp_dir().join(format!(
            "kitsune-evidencia-static-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(dir.join("css"));
        let _ = std::fs::create_dir_all(dir.join("js"));
        let _ = std::fs::write(dir.join("index.html"), "<html><body>hola</body></html>");
        let _ = std::fs::write(dir.join("css").join("style.css"), "body{}");
        let _ = std::fs::write(dir.join("js").join("script.js"), "console.log(1)");
        let kind = workspace_verify_kind(&dir);
        assert_eq!(kind, VerifyKind::Static);

        let mut ledger = EvidenceLedger::new();
        ledger.on_write("index.html");
        assert!(matches!(
            ledger.verify_action(AgentMode::Build, 0),
            VerifyAction::Nudge { attempt: 1, .. }
        ));

        // Un `echo` no limpia la evidencia pendiente.
        let dirty = ledger.dirty_files();
        let (call, args) = parsed_shell_call("e1", "echo hola");
        let exec = test_exec("hola", false, None);
        let res = call_result_from_exec(call, &args, &exec, kind, &dirty);
        if let Some(passed) = res.verify_passed {
            ledger.on_verify(passed, None);
        }
        assert_eq!(res.verify_passed, None);
        assert!(ledger.needs_verification());

        // La validación real sí la limpia y permite cerrar el turno sin nudges.
        let dirty = ledger.dirty_files();
        let (call, args) = parsed_shell_call(
            "e2",
            "Test-Path index.html; Select-String -Path index.html -Pattern '<body'",
        );
        let exec = test_exec("True\nindex.html:5:<body>", false, None);
        let res = call_result_from_exec(call, &args, &exec, kind, &dirty);
        assert_eq!(res.verify_passed, Some(true));
        if let Some(passed) = res.verify_passed {
            ledger.on_verify(passed, None);
        }
        assert!(!ledger.needs_verification());
        assert_eq!(
            ledger.verify_action(AgentMode::Build, 0),
            VerifyAction::Clear
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn turno_mock_en_proyecto_estatico_avisa_blood_verify_y_cierra_verificado() {
        let dir = std::env::temp_dir().join(format!(
            "kitsune-engine-static-mock-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(dir.join("css"));
        let _ = std::fs::create_dir_all(dir.join("js"));
        let _ = std::fs::write(dir.join("index.html"), "<html><body>hola</body></html>");
        let _ = std::fs::write(dir.join("css").join("style.css"), "body{}");
        let _ = std::fs::write(dir.join("js").join("script.js"), "console.log(1)");
        let config = EngineConfig {
            workspace: dir.clone(),
            state_dir: dir.join("state"),
            models: catalog_with_mock(),
            selected_model: 0,
            mode: AutonomyMode::AutoApprove,
        };
        let mut rt = SessionRuntime::new(config, LlmClient::new().expect("cliente"));
        rt.agent_mode = AgentMode::Build;
        rt.mcp_ready.store(true, Ordering::Relaxed);
        assert_eq!(workspace_verify_kind(&dir), VerifyKind::Static);

        let (evt_tx, evt_rx) = async_channel::bounded(4096);
        let control = TurnControl::new();
        run_turn(
            &mut rt,
            42,
            "verifica el proyecto".to_string(),
            Vec::new(),
            control,
            &evt_tx,
        )
        .await;

        let mut finished: Option<(StopReason, bool, u32)> = None;
        while let Ok(ev) = evt_rx.try_recv() {
            if let AgentEvent::TurnFinished {
                stop_reason,
                verified,
                iterations,
                ..
            } = ev
            {
                finished = Some((stop_reason, verified, iterations));
            }
        }
        assert_eq!(
            finished.map(|(reason, verified, _)| (reason, verified)),
            Some((StopReason::Completed, true)),
            "el turno en proyecto estático debe cerrar Completed verificado"
        );

        // El mock llama blood_verify (por "verifica"); en un proyecto estático
        // debe fallar y dejar un único aviso [Sistema] que redirige a exec_shell.
        let misuse_notices: Vec<&Message> = rt
            .context
            .messages
            .iter()
            .filter(|m| {
                m.role == Role::User
                    && m.content.starts_with("[Sistema]")
                    && m.content.contains("blood_verify no aplica")
            })
            .collect();
        assert_eq!(misuse_notices.len(), 1, "debe avisar una sola vez");
        assert!(
            misuse_notices[0].content.contains("exec_shell"),
            "el aviso debe redirigir a exec_shell: {}",
            misuse_notices[0].content
        );
        assert!(
            !misuse_notices[0].content.contains("Ejecuta blood_verify"),
            "el aviso no debe insistir en blood_verify"
        );
        // Sin archivos sucios no debe haber avisos de verificación obligatoria.
        assert!(
            !rt.context
                .messages
                .iter()
                .any(|m| m.content.contains("Verificación obligatoria en BUILD")),
            "no debe entrar en bucle de nudges de verificación"
        );

        drop(rt);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn workspace_sin_confianza_ignora_permisos_y_set_workspace_resetea_confianza() {
        let base = std::env::temp_dir().join(format!(
            "kitsune-engine-trust-policy-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&base);
        let ws1 = base.join("ws1");
        let ws2 = base.join("ws2");
        let _ = std::fs::create_dir_all(ws1.join(".kitsune"));
        let _ = std::fs::create_dir_all(&ws2);
        let _ = std::fs::write(
            ws1.join(".kitsune").join("permissions.json"),
            r#"["edit_file"]"#,
        );
        let config = EngineConfig {
            workspace: ws1.clone(),
            state_dir: base.join("state"),
            models: catalog_with_mock(),
            selected_model: 0,
            mode: AutonomyMode::Ask,
        };
        let mut rt = SessionRuntime::new(config, LlmClient::new().expect("cliente"));
        let args = json!({"path": "src/a.rs"});

        // Por defecto el workspace no es confiable: `.kitsune/permissions.json` se ignora.
        assert!(!rt.workspace_trusted);
        assert_eq!(rt.policy.evaluate("edit_file", &args).effect, Effect::Ask);

        // Con confianza activada, reset_session recarga la política con permisos del proyecto.
        rt.workspace_trusted = true;
        rt.reset_session("confianza activada");
        assert_eq!(rt.policy.evaluate("edit_file", &args).effect, Effect::Allow);

        // Cambiar de workspace retira la confianza antes de reconstruir la sesión.
        rt.set_workspace(ws2).expect("workspace válido");
        assert!(!rt.workspace_trusted);
        assert_eq!(rt.policy.evaluate("edit_file", &args).effect, Effect::Ask);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn set_workspace_trust_carga_y_descarga_mcp_del_proyecto() {
        let dir = std::env::temp_dir().join(format!(
            "kitsune-engine-trust-mcp-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(dir.join(".kitsune"));
        let _ = std::fs::write(
            crate::agent::mcp::mcp_config_path(&dir),
            r#"[{"name":"dummy","command":"binario-mcp-inexistente","enabled":false}]"#,
        );
        let config = EngineConfig {
            workspace: dir.clone(),
            state_dir: dir.join("state"),
            models: catalog_with_mock(),
            selected_model: 0,
            mode: AutonomyMode::Ask,
        };
        let (cmd_tx, cmd_rx) = async_channel::bounded(16);
        let (evt_tx, evt_rx) = async_channel::bounded(512);
        let handle = spawn_engine(config, cmd_rx, evt_tx).expect("spawn engine");

        // Arranque sin confianza: ningún servidor del proyecto se carga.
        let mut initial_untrusted = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while tokio::time::Instant::now() < deadline && !initial_untrusted {
            match tokio::time::timeout(Duration::from_millis(300), evt_rx.recv()).await {
                Ok(Ok(AgentEvent::McpStatus { servers })) => {
                    assert!(
                        servers.is_empty(),
                        "sin confianza no debe cargar MCP: {servers:?}"
                    );
                    initial_untrusted = true;
                }
                Ok(Ok(_)) => {}
                Ok(Err(_)) => break,
                Err(_) => {}
            }
        }
        assert!(initial_untrusted, "debe emitirse McpStatus inicial vacío");

        // Confiar en el workspace carga `.kitsune/mcp.json`.
        let _ = cmd_tx
            .send(Command::SetWorkspaceTrust { trusted: true })
            .await;
        let mut trusted_status = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while tokio::time::Instant::now() < deadline && trusted_status.is_empty() {
            match tokio::time::timeout(Duration::from_millis(300), evt_rx.recv()).await {
                Ok(Ok(AgentEvent::McpStatus { servers })) => trusted_status = servers,
                Ok(Ok(_)) => {}
                Ok(Err(_)) => break,
                Err(_) => {}
            }
        }
        assert_eq!(
            trusted_status.len(),
            1,
            "debe cargarse el servidor dummy: {trusted_status:?}"
        );
        assert_eq!(trusted_status[0].name, "dummy");
        assert_eq!(trusted_status[0].source, "mcp.json");
        assert_eq!(trusted_status[0].state, "inactivo");

        // Retirar la confianza descarga los servidores MCP del proyecto.
        let _ = cmd_tx
            .send(Command::SetWorkspaceTrust { trusted: false })
            .await;
        let mut untrusted_again = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while tokio::time::Instant::now() < deadline && !untrusted_again {
            match tokio::time::timeout(Duration::from_millis(300), evt_rx.recv()).await {
                Ok(Ok(AgentEvent::McpStatus { servers })) => {
                    untrusted_again = servers.is_empty();
                }
                Ok(Ok(_)) => {}
                Ok(Err(_)) => break,
                Err(_) => {}
            }
        }
        assert!(
            untrusted_again,
            "al retirar la confianza no deben quedar servidores MCP"
        );

        drop(cmd_tx);
        let _ = handle.await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
