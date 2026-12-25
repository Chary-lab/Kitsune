//! Bucle de agente con tool-calls, aprobaciones y eventos (H3–H5).
//!
//! `run_turn_with` es el motor de turno compartido por CLI y GUI:
//! - llama al proveedor OpenAI-compatible con herramientas;
//! - aplica la política Deny > Ask > Allow y pide aprobación al host cuando toca;
//! - emite `AgentEvent` (tool-calls, resultados, aprobaciones, preguntas, uso);
//! - soporta subagentes de solo lectura, `question`, diff y perfil read-only.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::{json, Value};

use crate::checkpoint;
use crate::context::{
    autocompact_enabled_from_env, autocompact_percent_from_env,
    autocompact_target_percent_from_env, compact_history_with_tokens, context_budget_for_model,
    history_tokens, prune_stale_tool_outputs_with_tokens, PRUNE_TRIGGER_PERCENT,
};
use crate::diff::{diff_lines_from_unified, diff_summary, unified_diff};
use crate::evidence::EvidenceLedger;
use crate::external::ExternalBackend;
use crate::guard::LoopGuard;
use crate::harness;
use crate::llm::{ImageInput, StreamDeltaKind, ToolChatProvider};
use crate::memory::Store;
use crate::modes::AgentMode;
use crate::permissions::{Decision, PermissionPolicy, PermissionRequest, Rule};
use crate::pod;
use crate::tools::{catalog_status, ToolRuntime};
use crate::{AgentEvent, TodoItem, TodoStatus, ToolOutput};

pub const SYSTEM_PROMPT: &str = "Eres Kitsune, un agente de código directo. Responde en español. \
Usa las herramientas (grep/grep_search, glob/list_dir, json_query, disk_usage, code_stats, diff, csv_query, toml_query, \
shell/exec_shell, process, read/read_file, write/write_file, edit/edit_file, blood_run, blood_test, todo, memory, subagent, orchestrate, question) \
cuando necesites inspeccionar o modificar el workspace. \
Prefiere siempre las herramientas nativas (list_dir, read, bgrep, bfd) sobre `shell`. \
Usa `question` cuando falte una decisión o dato imprescindible (objetivo ambiguo, alternativas con impacto, credenciales): una sola pregunta concreta y espera la respuesta; no adivines ni pruebes a ciegas. \
Usa `todo` para planes de varios pasos y `memory` para guardar hechos duraderos del proyecto. \
Usa `orchestrate` (MoA) para descomponer tareas de exploración en subagentes paralelos de solo lectura y sintetizar su respuesta. \
En shell, rg/fd/du/jq/awk resuelven a utilidades Blood; `blood_run`/`blood_test` ejecutan y validan módulos `.blood`. \
En Windows PowerShell 5.1 usa `;` en lugar de `&&` para encadenar comandos y cmdlets nativos (`Get-ChildItem`, `Get-Content`, `Select-String`, etc.) si no usas las herramientas `list_dir` / `bfd`. \
Pide confirmación antes de cambios grandes.";

/// Contexto explícito del host (SO y shell) inyectado en el prompt de sistema.
pub fn host_environment_prompt() -> String {
    let os = if cfg!(target_os = "windows") {
        "Windows"
    } else if cfg!(target_os = "macos") {
        "macOS"
    } else {
        "Linux"
    };
    let shell = if cfg!(target_os = "windows") {
        "PowerShell".to_string()
    } else {
        std::env::var("SHELL")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .map(|value| value.rsplit('/').next().unwrap_or(&value).to_string())
            .unwrap_or_else(|| "bash".to_string())
    };
    // El detalle de PowerShell 5.1 ya está en SYSTEM_PROMPT y en el bloque del
    // harness; aquí solo se aporta el dato volátil del host (OS y shell) para
    // no triplicar instrucciones en cada petición.
    format!("Entorno del host — OS: {os} · Shell: {shell}.")
}

pub const MAX_ITERATIONS: usize = 16;

/// Tope de caracteres por salida de subagente que se incorpora al historial del
/// agente principal o al prompt de síntesis MoA (cabeza + cola con aviso).
const SUBAGENT_OUTPUT_MAX_CHARS: usize = 6_000;
/// Tope de caracteres de diagnóstico adjuntados al resultado de una edición.
const MAX_HISTORY_DIAGNOSTIC_CHARS: usize = 1_600;

/// Recorta el centro de un texto largo conservando cabeza y cola.
fn truncate_middle_chars(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_string();
    }
    let marker_reserve = 96usize;
    let available = max_chars.saturating_sub(marker_reserve).max(2);
    let head_len = available / 2;
    let tail_len = available.saturating_sub(head_len);
    let head: String = text.chars().take(head_len).collect();
    let tail: String = text
        .chars()
        .rev()
        .take(tail_len)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let omitted = total.saturating_sub(head_len + tail_len);
    format!(
        "{head}\n…[recortado: {omitted} caracteres omitidos; acota el objetivo si necesitas más detalle]…\n{tail}"
    )
}

/// Deduplica líneas y acota diagnósticos largos conservando cabeza, cola y las
/// líneas con errores clave aunque queden en el tramo intermedio.
fn compact_diagnostics(diag: &str) -> String {
    let mut seen = HashSet::new();
    let mut lines: Vec<String> = Vec::new();
    for line in diag.lines() {
        let trimmed = line.trim_end();
        if trimmed.trim().is_empty() {
            if lines.last().is_some_and(|last| !last.is_empty()) {
                lines.push(String::new());
            }
            continue;
        }
        if seen.insert(trimmed.to_string()) {
            lines.push(trimmed.to_string());
        }
    }
    let joined = lines.join("\n");
    let total = joined.chars().count();
    if total <= MAX_HISTORY_DIAGNOSTIC_CHARS {
        return joined;
    }
    let is_key = |line: &str| {
        let lower = line.to_ascii_lowercase();
        lower.contains("error")
            || lower.contains("failed")
            || lower.contains("panicked")
            || lower.contains("denied")
    };
    let max = MAX_HISTORY_DIAGNOSTIC_CHARS;
    let head_budget = max * 3 / 5;
    let tail_budget = max / 4;
    let mut head_lines: Vec<&str> = Vec::new();
    let mut used_head = 0usize;
    let mut head_end = 0usize;
    for (index, line) in lines.iter().enumerate() {
        let cost = line.chars().count() + 1;
        if used_head + cost > head_budget && !head_lines.is_empty() {
            break;
        }
        used_head += cost;
        head_lines.push(line);
        head_end = index + 1;
    }
    let mut tail_lines: Vec<&str> = Vec::new();
    let mut used_tail = 0usize;
    let mut tail_start = lines.len();
    for (index, line) in lines.iter().enumerate().rev() {
        if index < head_end {
            break;
        }
        let cost = line.chars().count() + 1;
        if used_tail + cost > tail_budget && !tail_lines.is_empty() {
            break;
        }
        used_tail += cost;
        tail_lines.push(line);
        tail_start = index;
    }
    tail_lines.reverse();
    let middle = &lines[head_end..tail_start];
    let key_budget = max.saturating_sub(used_head + used_tail + 160);
    let mut key_lines: Vec<&str> = Vec::new();
    let mut used_key = 0usize;
    for line in middle {
        if is_key(line) {
            let cost = line.chars().count() + 1;
            if used_key + cost > key_budget && !key_lines.is_empty() {
                break;
            }
            used_key += cost;
            key_lines.push(line);
        }
    }
    let omitted = middle.len().saturating_sub(key_lines.len());
    let mut out = head_lines.join("\n");
    if omitted > 0 || !key_lines.is_empty() {
        out.push_str(&format!(
            "\n…[diagnóstico recortado: {omitted} líneas omitidas"
        ));
        if !key_lines.is_empty() {
            out.push_str("; errores clave: ");
            out.push_str(&key_lines.join(" | "));
        }
        out.push_str("; vuelve a ejecutar la verificación para ver el detalle]…\n");
    }
    out.push_str(&tail_lines.join("\n"));
    out
}

/// Iteraciones máximas por turno: `KITSUNE_MAX_ITERATIONS` (1..=64) o 16.
pub fn max_iterations_from_env() -> usize {
    std::env::var("KITSUNE_MAX_ITERATIONS")
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .map(|value| value.clamp(1, 64))
        .unwrap_or(MAX_ITERATIONS)
}

/// Decisión del usuario ante una solicitud de aprobación.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalDecision {
    AllowOnce,
    AllowSession,
    AllowProject,
    Deny,
}

/// Petición de aprobación mostrada al usuario (CLI o GUI).
#[derive(Debug, Clone, PartialEq)]
pub struct ApprovalRequest {
    pub call_id: String,
    pub tool: String,
    pub target: String,
    pub origin: String,
    pub reason: String,
    pub risk: String,
    pub arguments: Value,
}

/// Perfil de herramientas disponible en un turno.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolProfile {
    Full,
    ReadOnly,
}

/// Resultado resumido de un turno.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TurnOutcome {
    pub text: String,
    pub iterations: usize,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Tokens de prompt servidos desde la caché del proveedor en el turno.
    pub cached_tokens: u64,
    pub tool_calls: usize,
    pub cost_usd: f64,
    pub todos: Vec<TodoItem>,
    /// Sello de evidencia del turno (lecturas, ediciones, verificaciones).
    pub evidence: EvidenceLedger,
    /// El harness inyectó una corrección para exigir verificación tras editar.
    pub verification_nudged: bool,
    /// Avisos de la guarda de bucle (repeticiones exactas o errores seguidos).
    pub guard_nudges: usize,
    /// Veces que se autocompactó el contexto durante el turno.
    pub compactions: usize,
    /// Tokens estimados liberados por poda/autocompactación en el turno.
    pub tokens_compacted: usize,
    /// Salidas antiguas de herramientas podadas en el turno.
    pub pruned_messages: usize,
    /// Argumentos voluminosos de tool_calls antiguos podados en el turno.
    pub pruned_tool_calls: usize,
    /// Mensajes del usuario inyectados en vivo durante el turno.
    pub injected_messages: usize,
    /// Presupuesto de contexto efectivo usado en el turno (ventana del modelo
    /// o override de entorno).
    pub context_budget: usize,
    /// Se alcanzó el límite de pasos o la guarda detectó estancamiento y se
    /// pidió una respuesta final sin más herramientas.
    pub step_limit_reached: bool,
}

/// Ganchos del host para un turno.
pub type AnswerCallback<'a> = &'a mut dyn FnMut(&str, &str) -> String;

/// Cola compartida de mensajes del usuario para inyectar en vivo durante un
/// turno en curso: antes de cada llamada al modelo se drenan los mensajes
/// pendientes y se añaden al historial como indicaciones del usuario.
pub type LiveMessageQueue = Arc<Mutex<VecDeque<String>>>;

pub struct TurnConfig<'a> {
    pub extra_context: &'a str,
    pub profile: ToolProfile,
    /// Modo de operación (Plan fuerza solo lectura).
    pub mode: AgentMode,
    /// Id de la sesión activa (para eventos, planes y checkpoints).
    pub session_id: &'a str,
    /// Almacén SQLite opcional para persistir el plan (`todo`) y la memoria.
    pub store: Option<&'a Store>,
    /// Archivo de checkpoints donde registrar escrituras para poder deshacerlas.
    pub checkpoint_log: Option<&'a std::path::Path>,
    pub cancel: Option<&'a AtomicBool>,
    pub on_event: &'a mut dyn FnMut(AgentEvent),
    pub approve: &'a mut dyn FnMut(&ApprovalRequest) -> ApprovalDecision,
    pub answer: Option<AnswerCallback<'a>>,
    /// Presupuesto de tokens para compactar el historial. `0` = automático:
    /// se usa la ventana de contexto publicada para el modelo activo (o una
    /// heurística), salvo override explícito de `KITSUNE_CONTEXT_TOKENS`.
    pub context_budget: usize,
    /// Contrato de evidencia: si hubo ediciones y ninguna verificación, el
    /// harness inyecta una corrección y da un paso extra al modelo.
    pub verify_gate: bool,
    /// Herramientas externas MCP/LSP disponibles en el turno (solo perfil Full).
    pub external: Option<&'a mut dyn ExternalBackend>,
    /// Estado vivo del workspace para el `<system-reminder>` efímero.
    pub live_context: Option<harness::LiveContext>,
    /// Ejecuta auto-diagnóstico (cargo check / blood check) tras editar.
    pub auto_diagnostics: bool,
    /// Imágenes adjuntas al mensaje del usuario (visión, modelos multimodales).
    pub user_images: Vec<ImageInput>,
    /// Proveedor propio para subagentes (MoA); `None` hereda del activo.
    pub subagent_provider: Option<Arc<dyn ToolChatProvider>>,
    /// Ciclo POD activo (herramienta `pod`, protocolo y recordatorio de checks).
    pub pod_enabled: bool,
    /// Comportamiento de trabajo del agente (Equilibrado por defecto).
    pub agent_behavior: harness::AgentBehavior,
    /// Cola opcional de mensajes del usuario para inyección en vivo.
    pub live_messages: Option<LiveMessageQueue>,
    /// Límite de iteraciones de herramientas para el turno (`None` = entorno).
    pub max_iterations: Option<usize>,
}

impl<'a> TurnConfig<'a> {
    pub fn new(
        on_event: &'a mut dyn FnMut(AgentEvent),
        approve: &'a mut dyn FnMut(&ApprovalRequest) -> ApprovalDecision,
    ) -> Self {
        Self {
            extra_context: "",
            profile: ToolProfile::Full,
            mode: AgentMode::Code,
            session_id: "",
            store: None,
            checkpoint_log: None,
            cancel: None,
            on_event,
            approve,
            answer: None,
            context_budget: 0,
            verify_gate: false,
            external: None,
            live_context: None,
            auto_diagnostics: true,
            user_images: Vec::new(),
            subagent_provider: None,
            pod_enabled: true,
            agent_behavior: harness::AgentBehavior::Balanced,
            live_messages: None,
            max_iterations: None,
        }
    }
}

/// Añade un `<system-reminder>` a la última entrada de una copia efímera del
/// historial (nunca al historial visible/persistido del usuario).
fn inject_live_reminder(request: &mut Vec<Value>, reminder: &str) {
    if reminder.trim().is_empty() {
        return;
    }
    if let Some(last) = request.last_mut() {
        if let Some(text) = last.get_mut("content").and_then(|value| value.as_str()) {
            let updated = format!("{text}\n\n{reminder}");
            last["content"] = Value::String(updated);
            return;
        }
        if let Some(parts) = last
            .get_mut("content")
            .and_then(|value| value.as_array_mut())
        {
            parts.push(json!({"type": "text", "text": reminder}));
            return;
        }
    }
    request.push(json!({"role": "user", "content": reminder}));
}

/// ¿Está la herramienta permitida en el perfil indicado?
pub fn tool_allowed_in_profile(name: &str, profile: ToolProfile) -> bool {
    let name = crate::tools::canonical_tool_name(name);
    match profile {
        ToolProfile::Full => true,
        ToolProfile::ReadOnly => !matches!(
            name,
            "write"
                | "edit"
                | "shell"
                | "subagent"
                | "orchestrate"
                | "memory"
                | "blood_run"
                | "blood_test"
                | "process"
        ),
    }
}

/// Configuración de orquestación multi-agente (MoA, estilo Hermes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MoaConfig {
    pub workers: usize,
    pub synthesize: bool,
}

impl Default for MoaConfig {
    fn default() -> Self {
        Self {
            workers: 3,
            synthesize: true,
        }
    }
}

impl MoaConfig {
    /// Lee `KITSUNE_MOA_WORKERS` (1..=8) y `KITSUNE_MOA_SYNTHESIZE` (0/false).
    pub fn from_env() -> Self {
        let mut config = Self::default();
        if let Ok(raw) = std::env::var("KITSUNE_MOA_WORKERS") {
            if let Ok(workers) = raw.trim().parse::<usize>() {
                config.workers = workers.clamp(1, 8);
            }
        }
        if let Ok(raw) = std::env::var("KITSUNE_MOA_SYNTHESIZE") {
            let normalized = raw.trim().to_ascii_lowercase();
            config.synthesize = !matches!(normalized.as_str(), "0" | "false" | "no" | "off");
        }
        config
    }

    /// Resumen legible para la GUI/CLI.
    pub fn summary(&self) -> String {
        format!(
            "MoA: hasta {} subagentes en paralelo · síntesis {}",
            self.workers,
            if self.synthesize {
                "activada"
            } else {
                "desactivada"
            }
        )
    }
}

/// Disponibilidad del catálogo cacheada por `(cwd, KITSUNE_BLOOD_TOOLS_DIR)`:
/// `catalog_status()` sondea binarios en disco y la lista no debería cambiar
/// entre turnos del mismo workspace; así se evita repetir el sondeo en cada
/// llamada al modelo.
fn available_tool_names() -> Vec<String> {
    type CacheKey = (std::path::PathBuf, Option<String>);
    static CACHE: OnceLock<Mutex<HashMap<CacheKey, Vec<String>>>> = OnceLock::new();
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let key: CacheKey = (cwd, std::env::var("KITSUNE_BLOOD_TOOLS_DIR").ok());
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock() {
        if let Some(names) = guard.get(&key) {
            return names.clone();
        }
    }
    let names: Vec<String> = catalog_status()
        .into_iter()
        .filter(|tool| tool.available)
        .map(|tool| tool.name.to_string())
        .collect();
    if let Ok(mut guard) = cache.lock() {
        guard.insert(key, names.clone());
    }
    names
}

/// Definiciones de herramientas para el modelo (filtradas por disponibilidad y perfil).
///
/// Solo se anuncian los nombres canónicos: los alias históricos (`read_file`,
/// `write_file`, `edit_file`, `grep_search`, `exec_shell`) siguen aceptándose
/// al ejecutar y se mencionan en la descripción, pero no duplican su esquema
/// JSON en cada petición.
pub fn tool_defs_for(profile: ToolProfile) -> Vec<Value> {
    let available = available_tool_names();
    let mut defs = Vec::new();
    for (name, description, properties, required) in [
        (
            "grep",
            "Busca con bgrep (rg): regex, filtros y contexto. Alias: grep_search.",
            json!({"pattern":{"type":"string"},"path":{"type":"string"},"glob":{"type":["string","array"]},"type":{"type":"string"},"fixed":{"type":"boolean"},"ignore_case":{"type":"boolean"},"word":{"type":"boolean"},"hidden":{"type":"boolean"},"no_ignore":{"type":"boolean"},"context":{"type":"integer"},"max_matches":{"type":"integer"},"files_only":{"type":"boolean"}}),
            json!(["pattern"]),
        ),
        (
            "glob",
            "Lista archivos con bfd (fd).",
            json!({"pattern":{"type":"string"},"path":{"type":"string"},"extensions":{"type":"array"},"kind":{"type":"string"},"max_depth":{"type":"integer"},"hidden":{"type":"boolean"},"no_ignore":{"type":"boolean"},"max_results":{"type":"integer"},"regex":{"type":"boolean"}}),
            json!([]),
        ),
        (
            "json_query",
            "Consulta JSON con bjq (jq 1.8).",
            json!({"filter":{"type":"string"},"files":{"type":"array"},"compact":{"type":"boolean"},"raw":{"type":"boolean"},"slurp":{"type":"boolean"},"null_input":{"type":"boolean"}}),
            json!(["filter", "files"]),
        ),
        (
            "disk_usage",
            "Analiza uso de disco con bdu (JSON).",
            json!({"path":{"type":"string"},"top":{"type":"integer"},"by_ext":{"type":"boolean"},"one_file_system":{"type":"boolean"},"exclude":{"type":"array"}}),
            json!([]),
        ),
        (
            "code_stats",
            "Cuenta líneas por lenguaje con blood-loc.",
            json!({"path":{"type":"string"},"sort":{"type":"string"},"types":{"type":"array"},"hidden":{"type":"boolean"},"no_ignore":{"type":"boolean"}}),
            json!([]),
        ),
        (
            "diff",
            "Compara dos archivos del workspace y devuelve el diff unificado.",
            json!({"old_path":{"type":"string"},"new_path":{"type":"string"}}),
            json!(["old_path", "new_path"]),
        ),
        (
            "csv_query",
            "Consulta CSV/TSV con bcsv (solo lectura).",
            json!({"file":{"type":"string"},"command":{"type":"string"},"columns":{"type":"string"},"column":{"type":"string"},"op":{"type":"string"},"value":{"type":"string"},"start":{"type":"integer"},"len":{"type":"integer"}}),
            json!(["file"]),
        ),
        (
            "toml_query",
            "Consulta un TOML con btoml (JSON o clave).",
            json!({"file":{"type":"string"},"key":{"type":"string"}}),
            json!(["file"]),
        ),
        (
            "shell",
            "Ejecuta un comando en la shell del workspace con salida en vivo (stdout/stderr), timeout y background; rg/fd/du/jq/awk usan Blood. Alias: exec_shell.",
            json!({"command":{"type":"string"},"cwd":{"type":"string"},"timeout_ms":{"type":"integer"},"env":{"type":"object"},"background":{"type":"boolean"}}),
            json!(["command"]),
        ),
        (
            "read",
            "Lee un archivo por rangos de línea. Alias: read_file.",
            json!({"path":{"type":"string"},"offset":{"type":"integer"},"limit":{"type":"integer"}}),
            json!(["path"]),
        ),
        (
            "write",
            "Crea o sobrescribe un archivo del workspace. Alias: write_file.",
            json!({"path":{"type":"string"},"content":{"type":"string"}}),
            json!(["path", "content"]),
        ),
        (
            "edit",
            "Reemplaza texto exacto en un archivo. Alias: edit_file.",
            json!({"path":{"type":"string"},"old":{"type":"string"},"new":{"type":"string"},"replace_all":{"type":"boolean"}}),
            json!(["path", "old", "new"]),
        ),
        (
            "list_dir",
            "Lista un directorio del workspace (profundidad y ocultos configurables).",
            json!({"path":{"type":"string"},"depth":{"type":"integer"},"show_hidden":{"type":"boolean"},"limit":{"type":"integer"}}),
            json!([]),
        ),
        (
            "process",
            "Gestiona procesos en segundo plano lanzados con shell/exec_shell background=true: lista, consulta salida o termina.",
            json!({"action":{"type":"string","enum":["list","output","kill"]},"id":{"type":"string"}}),
            json!(["action"]),
        ),
        (
            "blood_run",
            "Compila y ejecuta un script .blood del workspace con el compilador Blood local (v0.0.22: sin `print`/`input`/`import`/`let mut`; usa `pub fn main() needs { std.sys.Stdio } fails { std.sys.IoError } { std.sys.Stdio.write_out(\"hola\\n\")? }`, lectura con `std.bytes.Bytes.new()` + `read_in(mut b)?`, rutas completas y `${expr}`).",
            json!({"file":{"type":"string"},"args":{"type":"array"},"timeout_ms":{"type":"integer"}}),
            json!(["file"]),
        ),
        (
            "blood_test",
            "Ejecuta los tests Blood de un paquete o archivo .blood del workspace (motor vm o native). Sintaxis v0.0.22: `test \"nombre\" { assert ... }`, sin `import`/`let mut`; errores del compilador en la salida.",
            json!({"target":{"type":"string"},"engine":{"type":"string","enum":["vm","native"]},"filter":{"type":"string"},"list":{"type":"boolean"},"timeout_ms":{"type":"integer"}}),
            json!([]),
        ),
    ] {
        if !available.iter().any(|item| item == name) || !tool_allowed_in_profile(name, profile) {
            continue;
        }
        defs.push(json!({
            "type": "function",
            "function": {
                "name": name,
                "description": description,
                "parameters": {"type": "object", "properties": properties, "required": required}
            }
        }));
    }
    if tool_allowed_in_profile("todo", profile) {
        defs.push(json!({
            "type": "function",
            "function": {
                "name": "todo",
                "description": "Actualiza el plan de tareas del turno. Envía la lista completa de tareas con su estado (pending, in_progress o completed) y prioridad (high, medium, low).",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "items": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "content": {"type": "string"},
                                    "status": {"type": "string", "enum": ["pending", "in_progress", "completed"]},
                                    "priority": {"type": "string", "enum": ["high", "medium", "low"]}
                                },
                                "required": ["content", "status"]
                            }
                        }
                    },
                    "required": ["items"]
                }
            }
        }));
    }
    if tool_allowed_in_profile("memory", profile) {
        defs.push(json!({
            "type": "function",
            "function": {
                "name": "memory",
                "description": "Lee o modifica la memoria curada persistente del proyecto. Acciones: add (guarda un hecho duradero), forget (olvida por id), list (lista recuerdos) o search (busca por texto).",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "action": {"type": "string", "enum": ["add", "forget", "list", "search"]},
                        "scope": {"type": "string", "enum": ["proyecto", "global"]},
                        "text": {"type": "string"},
                        "id": {"type": "integer"},
                        "query": {"type": "string"}
                    },
                    "required": ["action"]
                }
            }
        }));
    }
    if tool_allowed_in_profile("question", profile) {
        defs.push(json!({
            "type": "function",
            "function": {
                "name": "question",
                "description": "Haz UNA pregunta concreta al usuario y espera su respuesta antes de continuar. Úsala cuando el objetivo sea ambiguo, falten datos imprescindibles (p. ej. qué construir, credenciales, alcance) o haya que elegir entre alternativas con impacto; no la uses para lo que puedas descubrir leyendo el repositorio con herramientas.",
                "parameters": {"type": "object", "properties": {"prompt": {"type": "string"}}, "required": ["prompt"]}
            }
        }));
    }
    if tool_allowed_in_profile("subagent", profile) {
        defs.push(json!({
            "type": "function",
            "function": {
                "name": "subagent",
                "description": "Lanza subagentes de solo lectura con historial aislado. Con 'prompt' ejecuta uno; con 'tasks' (lista de objetivos) los ejecuta en paralelo y, si synthesize=true, sintetiza sus respuestas (MoA).",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "prompt": {"type": "string"},
                        "tasks": {"type": "array", "items": {"type": "string"}},
                        "synthesize": {"type": "boolean"}
                    }
                }
            }
        }));
    }
    if tool_allowed_in_profile("orchestrate", profile) {
        defs.push(json!({
            "type": "function",
            "function": {
                "name": "orchestrate",
                "description": "Orquestación multi-agente (Mixture of Agents): delega en paralelo varias tareas de exploración de solo lectura y sintetiza una respuesta final coherente.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "objective": {"type": "string"},
                        "tasks": {"type": "array", "items": {"type": "string"}},
                        "synthesize": {"type": "boolean"}
                    },
                    "required": ["objective", "tasks"]
                }
            }
        }));
    }
    if tool_allowed_in_profile("pod", profile) {
        defs.push(json!({
            "type": "function",
            "function": {
                "name": "pod",
                "description": "Ciclo POD (Organic Driven Development + TDD) del turno. Acción 'plan': declara contrato, nivel, DoD y plan de checks antes de editar. Acción 'check': ejecuta la escalera de checks del stack (o los indicados en 'checks') y devuelve evidencia verificable; requiere modo Código y aprobación como shell.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "action": {"type": "string", "enum": ["plan", "check"]},
                        "objective": {"type": "string"},
                        "touched": {"type": "integer"},
                        "sensitive": {"type": "boolean"},
                        "level": {"type": "integer"},
                        "checks": {"type": "array", "items": {"type": "string"}}
                    },
                    "required": ["action"]
                }
            }
        }));
    }
    defs
}

/// Definiciones de herramientas del agente principal.
pub fn tool_defs() -> Vec<Value> {
    tool_defs_for(ToolProfile::Full)
}

/// Ruta/comando sobre el que se evalúa el permiso de una herramienta.
pub fn permission_target(name: &str, args: &Value) -> String {
    let name = crate::tools::canonical_tool_name(name);
    let text = match name {
        "shell" => args
            .get("command")
            .and_then(|v| v.as_str())
            .unwrap_or("shell")
            .chars()
            .take(200)
            .collect::<String>(),
        "json_query" => args
            .get("files")
            .and_then(|v| v.as_array())
            .and_then(|items| items.first())
            .and_then(|v| v.as_str())
            .unwrap_or(".")
            .to_string(),
        "blood_run" | "blood_test" => args
            .get("file")
            .or_else(|| args.get("target"))
            .or_else(|| args.get("path"))
            .and_then(|v| v.as_str())
            .unwrap_or("blood")
            .to_string(),
        "subagent" | "orchestrate" | "question" | "todo" | "memory" | "process" => name.to_string(),
        "pod" => match pod_checks_from_args(args) {
            Some(checks) => format!("checks: {}", checks.join(", ")),
            None => "checks detectados del stack".to_string(),
        },
        _ if name.starts_with("mcp__") => name.to_string(),
        _ if name.starts_with("lsp__") => args
            .get("path")
            .and_then(|v| v.as_str())
            .unwrap_or(name)
            .to_string(),
        _ => args
            .get("path")
            .or_else(|| args.get("cwd"))
            .or_else(|| args.get("file"))
            .or_else(|| args.get("old_path"))
            .and_then(|v| v.as_str())
            .unwrap_or(".")
            .to_string(),
    };
    text
}

/// Clasificación legible de riesgo para la UI de aprobación.
pub fn risk_of(name: &str) -> &'static str {
    let name = crate::tools::canonical_tool_name(name);
    if name.starts_with("lsp__") {
        return "lectura (LSP)";
    }
    if name.starts_with("mcp__") {
        return "herramienta MCP externa";
    }
    match name {
        "write" | "edit" => "escritura",
        "shell" | "process" => "ejecución de comandos",
        "blood_run" | "blood_test" => "ejecución de código Blood",
        "subagent" | "orchestrate" => "orquestación multi-agente (solo lectura)",
        "question" => "pregunta al usuario",
        "todo" => "plan de tareas",
        "memory" => "memoria curada",
        "pod" => "verificación POD (checks)",
        _ => "lectura",
    }
}

fn denied_output(message: String) -> ToolOutput {
    let mut output = ToolOutput::text(message, "aprobación");
    output.is_error = true;
    output
}

fn cancelled(cancel: Option<&AtomicBool>) -> bool {
    cancel
        .map(|flag| flag.load(Ordering::SeqCst))
        .unwrap_or(false)
}

fn read_workspace_text(runtime: &ToolRuntime, args: &Value) -> Option<String> {
    let raw = args.get("path").and_then(|v| v.as_str())?;
    // Validación defensiva: nunca leer fuera del workspace, ni con rutas
    // absolutas ni con `..`, aunque el llamador ya haya ejecutado la tool.
    let path = crate::tools::fs::validate_path(&runtime.root, raw, false).ok()?;
    std::fs::read_to_string(path).ok()
}

fn parse_todos(arguments: &Value) -> Result<Vec<TodoItem>, String> {
    let raw = arguments
        .get("items")
        .and_then(|value| value.as_array())
        .ok_or_else(|| "falta 'items' (lista de tareas)".to_string())?;
    let mut items = Vec::new();
    for item in raw {
        let content = item
            .get("content")
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .ok_or_else(|| "cada tarea necesita 'content'".to_string())?;
        let status = TodoStatus::parse(
            item.get("status")
                .and_then(|value| value.as_str())
                .unwrap_or("pending"),
        );
        let priority = item
            .get("priority")
            .and_then(|value| value.as_str())
            .unwrap_or("medium")
            .trim()
            .to_ascii_lowercase();
        items.push(TodoItem {
            content: content.to_string(),
            status,
            priority,
        });
    }
    Ok(items)
}

fn memory_output(store: Option<&Store>, arguments: &Value) -> ToolOutput {
    let fail = |message: String| {
        let mut out = ToolOutput::text(format!("ERROR memory: {message}"), "rust:memory");
        out.is_error = true;
        out
    };
    let Some(store) = store else {
        return fail("memoria curada no disponible en este host".to_string());
    };
    let action = arguments
        .get("action")
        .and_then(|value| value.as_str())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let result: Result<String, String> = match action.as_str() {
        "add" => {
            let text = arguments
                .get("text")
                .and_then(|value| value.as_str())
                .map(str::trim)
                .unwrap_or("");
            if text.is_empty() {
                Err("falta 'text' para guardar un recuerdo".to_string())
            } else {
                let scope = arguments
                    .get("scope")
                    .and_then(|value| value.as_str())
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .unwrap_or("proyecto");
                if scope != "proyecto" && scope != "global" {
                    Err("scope debe ser 'proyecto' o 'global'".to_string())
                } else {
                    match store.add_or_update_memory(scope, text) {
                        Ok((id, created)) => {
                            let mut message = if created {
                                format!("Recuerdo guardado #{id} ({scope}): {text}")
                            } else {
                                format!(
                                    "Recuerdo ya existente #{id} ({scope}); actualizado: {text}"
                                )
                            };
                            match crate::learning::auto_curate_memory(store) {
                                Ok(Some(report)) => message.push_str(&format!(
                                    "\nCuraduría automática: memoria {}→{} (duplicados {}, recortados {})",
                                    report.before,
                                    report.after,
                                    report.removed_duplicates,
                                    report.removed_over_budget
                                )),
                                Ok(None) => {}
                                Err(error) => {
                                    message.push_str(&format!("\nAviso de curaduría: {error}"))
                                }
                            }
                            Ok(message)
                        }
                        Err(error) => Err(error.to_string()),
                    }
                }
            }
        }
        "forget" => {
            let Some(id) = arguments.get("id").and_then(|value| value.as_i64()) else {
                return fail("falta 'id' numérico".to_string());
            };
            store
                .forget_memory(id)
                .map(|removed| {
                    if removed {
                        format!("Recuerdo #{id} olvidado.")
                    } else {
                        format!("No existe el recuerdo #{id}.")
                    }
                })
                .map_err(|error| error.to_string())
        }
        "list" => {
            let scope = arguments
                .get("scope")
                .and_then(|value| value.as_str())
                .map(str::trim)
                .filter(|value| !value.is_empty());
            store
                .list_memories(scope)
                .map(|entries| {
                    if entries.is_empty() {
                        "(sin recuerdos)".to_string()
                    } else {
                        entries
                            .into_iter()
                            .map(|entry| format!("[{}] #{} {}", entry.scope, entry.id, entry.text))
                            .collect::<Vec<_>>()
                            .join("\n")
                    }
                })
                .map_err(|error| error.to_string())
        }
        "search" => {
            let query = arguments
                .get("query")
                .or_else(|| arguments.get("text"))
                .and_then(|value| value.as_str())
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            if query.is_empty() {
                Err("falta 'query' para buscar".to_string())
            } else {
                store
                    .list_memories(None)
                    .map(|entries| {
                        let hits: Vec<String> = entries
                            .into_iter()
                            .filter(|entry| entry.text.to_ascii_lowercase().contains(&query))
                            .map(|entry| format!("[{}] #{} {}", entry.scope, entry.id, entry.text))
                            .collect();
                        if hits.is_empty() {
                            "(sin coincidencias)".to_string()
                        } else {
                            hits.join("\n")
                        }
                    })
                    .map_err(|error| error.to_string())
            }
        }
        _ => Err("acción desconocida; usa add, forget, list o search".to_string()),
    };
    match result {
        Ok(text) => ToolOutput::text(text, "rust:memory"),
        Err(message) => fail(message),
    }
}

/// Checks explícitos pasados a la herramienta `pod` (máx. `MAX_POD_CHECKS`).
fn pod_checks_from_args(args: &Value) -> Option<Vec<String>> {
    let raw = args.get("checks")?.as_array()?;
    let checks: Vec<String> = raw
        .iter()
        .filter_map(|value| value.as_str())
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .take(pod::MAX_POD_CHECKS)
        .map(str::to_string)
        .collect();
    if checks.is_empty() {
        None
    } else {
        Some(checks)
    }
}

/// Ejecuta la acción POD del turno: `plan` (contrato + DoD + plan de checks) o
/// `check` (escalera real de checks con evidencia y registro en SQLite).
fn pod_output(
    runtime: &ToolRuntime,
    store: Option<&Store>,
    session_id: &str,
    arguments: &Value,
    allow_check: bool,
) -> ToolOutput {
    let fail = |message: String| {
        let mut out = ToolOutput::text(format!("ERROR pod: {message}"), "rust:pod");
        out.is_error = true;
        out
    };
    let action = arguments
        .get("action")
        .and_then(|value| value.as_str())
        .map(|value| value.trim().to_ascii_lowercase())
        .unwrap_or_else(|| "plan".to_string());
    let objective = arguments
        .get("objective")
        .or_else(|| arguments.get("prompt"))
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .unwrap_or("objetivo del turno")
        .to_string();
    let touched = arguments
        .get("touched")
        .and_then(|value| value.as_u64())
        .unwrap_or(0) as usize;
    let sensitive = arguments
        .get("sensitive")
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    match action.as_str() {
        "" | "plan" | "contract" => {
            let contract = pod::build_contract(&runtime.root, &objective, touched, sensitive);
            let plan = pod::build_plan(&contract);
            let text = pod::describe_plan(&contract, &plan);
            let mut out = ToolOutput::text(text, "rust:pod");
            out.metadata.extra = json!({
                "pod": true,
                "action": "plan",
                "level": contract.level,
                "checks": contract.checks,
                "steps": plan.steps
            });
            out
        }
        "check" => {
            if !allow_check {
                return fail(
                    "la acción check requiere modo Código (en modo Plan no se ejecutan comandos)"
                        .to_string(),
                );
            }
            let checks =
                pod_checks_from_args(arguments).unwrap_or_else(|| pod::detect_checks(&runtime.root));
            let level = arguments
                .get("level")
                .and_then(|value| value.as_u64())
                .map(|value| value.min(2) as u8)
                .unwrap_or_else(|| pod::estimate_level(&objective, touched, sensitive));
            let result = pod::run_checks(runtime, &objective, level, &checks);
            if let (Some(store), false) = (store, session_id.is_empty()) {
                let plan = pod::PodPlan {
                    objective: objective.clone(),
                    level,
                    steps: Vec::new(),
                    checks: checks.clone(),
                    definition_of_done: Vec::new(),
                };
                let plan_json = serde_json::to_string(&plan).unwrap_or_else(|_| "{}".to_string());
                let checks_json =
                    serde_json::to_string(&result.results).unwrap_or_else(|_| "[]".to_string());
                let _ = store.record_pod_run(
                    session_id,
                    &objective,
                    level,
                    &plan_json,
                    &checks_json,
                    result.passed,
                );
            }
            let text = pod::describe_result(&result);
            let mut out = ToolOutput::text(text, "rust:pod");
            out.is_error = !result.passed;
            out.metadata.extra = json!({
                "pod": true,
                "action": "check",
                "level": level,
                "passed": result.passed,
                "checks": result
                    .results
                    .iter()
                    .map(|item| json!({"check": item.check, "passed": item.passed}))
                    .collect::<Vec<_>>()
            });
            out
        }
        other => fail(format!(
            "acción desconocida '{other}'; usa 'plan' para declarar el contrato o 'check' para ejecutar los checks"
        )),
    }
}

/// ¿El bloque del harness presente en `system` ya coincide byte a byte con el
/// deseado (y aparece una sola vez)? Permite saltar la reconstrucción en cada
/// turno para mantener estable el prefijo cacheado del proveedor.
fn harness_block_matches(system: &str, desired: &str) -> bool {
    if system.matches(harness::HARNESS_START).count() != 1
        || system.matches(harness::HARNESS_END).count() != 1
    {
        return false;
    }
    let Some(start) = system.find(harness::HARNESS_START) else {
        return false;
    };
    let Some(relative_end) = system[start..].find(harness::HARNESS_END) else {
        return false;
    };
    let end = start + relative_end + harness::HARNESS_END.len();
    system.get(start..end) == Some(desired)
}

fn update_system_mode(
    history: &mut [Value],
    mode: AgentMode,
    provider_name: &str,
    model: &str,
    pod_enabled: bool,
    behavior: harness::AgentBehavior,
) {
    let Some(current) = history
        .first()
        .and_then(|first| first.get("content"))
        .and_then(Value::as_str)
    else {
        return;
    };
    if !current.starts_with(SYSTEM_PROMPT) {
        return;
    }
    let desired_harness =
        harness::harness_prompt_with_options(provider_name, model, pod_enabled, behavior);
    let mode_text = mode.instructions();
    let host_present = current.contains("OS:");
    let mode_present = mode_text_all_present(current, mode_text);
    let harness_matches = harness_block_matches(current, &desired_harness);
    // Camino rápido: mismo host, modo, modelo, POD y comportamiento → el
    // prefijo de sistema no se toca ni se reasigna (cache hit garantizado).
    if host_present && mode_present && harness_matches {
        return;
    }
    let mut updated = current.to_string();
    if !host_present {
        let host_env = host_environment_prompt();
        let marker = updated
            .find("\n\n")
            .map(|index| index + 2)
            .unwrap_or(updated.len());
        updated.insert_str(marker, &format!("{host_env}\n\n"));
    }
    if !mode_present {
        let mut replaced = false;
        for candidate in [AgentMode::Plan, AgentMode::Code] {
            let old = candidate.instructions();
            if old != mode_text && updated.contains(old) {
                updated = updated.replace(old, mode_text);
                replaced = true;
                break;
            }
        }
        if !replaced && !updated.contains(mode_text) {
            updated.push_str("\n\n");
            updated.push_str(mode_text);
        }
    }
    harness::ensure_harness_block_with_options(
        &mut updated,
        provider_name,
        model,
        pod_enabled,
        behavior,
    );
    if updated != current {
        if let Some(first) = history.first_mut() {
            first["content"] = Value::String(updated);
        }
    }
}

fn mode_text_all_present(system: &str, mode_text: &str) -> bool {
    system.contains(mode_text)
}

/// Ejecuta un turno completo con ganchos del host. Acepta cualquier proveedor
/// con herramientas (`OpenAiProvider`, `AnthropicProvider`, `AgentProvider`).
pub fn run_turn_with<P: ToolChatProvider + ?Sized>(
    provider: &P,
    runtime: &ToolRuntime,
    policy: &PermissionPolicy,
    history: &mut Vec<Value>,
    user_prompt: &str,
    config: &mut TurnConfig<'_>,
) -> Result<TurnOutcome, String> {
    let turn_id = format!(
        "turn-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
    );
    let profile = if config.mode == AgentMode::Plan {
        ToolProfile::ReadOnly
    } else {
        config.profile
    };
    let has_system = history
        .first()
        .and_then(|message| message.get("role"))
        .and_then(|role| role.as_str())
        == Some("system");
    if !has_system {
        let mut system = SYSTEM_PROMPT.to_string();
        system.push_str("\n\n");
        system.push_str(&host_environment_prompt());
        system.push_str("\n\n");
        system.push_str(&harness::harness_prompt_with_options(
            provider.name(),
            provider.model(),
            config.pod_enabled,
            config.agent_behavior,
        ));
        system.push_str("\n\n");
        system.push_str(config.mode.instructions());
        if !config.extra_context.trim().is_empty() {
            system.push_str("\n\n");
            system.push_str(config.extra_context.trim());
        }
        history.insert(0, json!({"role": "system", "content": system}));
    } else {
        // Cambio de modo en una sesión existente: actualiza solo el bloque de
        // modo del prompt propio de Kitsune (nunca un sistema ajeno).
        update_system_mode(
            history,
            config.mode,
            provider.name(),
            provider.model(),
            config.pod_enabled,
            config.agent_behavior,
        );
    }
    if config.user_images.is_empty() {
        history.push(json!({"role": "user", "content": user_prompt}));
    } else {
        let mut parts = vec![json!({"type": "text", "text": user_prompt})];
        for image in &config.user_images {
            parts.push(image.openai_part());
        }
        history.push(json!({"role": "user", "content": Value::Array(parts)}));
    }
    (config.on_event)(AgentEvent::TurnStarted {
        session_id: config.session_id.to_string(),
        turn_id: turn_id.clone(),
        model: provider.model().to_string(),
    });

    let mut tools = tool_defs_for(profile);
    if !config.pod_enabled {
        // Interruptor POD apagado: ni la herramienta ni su descripción llegan
        // al modelo (y una llamada residual se deniega más abajo).
        tools.retain(|def| {
            def.pointer("/function/name")
                .and_then(|value| value.as_str())
                != Some("pod")
        });
    }
    let mut external_names: HashSet<String> = HashSet::new();
    if profile == ToolProfile::Full {
        if let Some(backend) = config.external.as_deref() {
            for tool in backend.tools() {
                if external_names.insert(tool.name.clone()) {
                    let description: String = tool.description.chars().take(150).collect();
                    tools.push(json!({
                        "type": "function",
                        "function": {
                            "name": tool.name,
                            "description": description,
                            "parameters": tool.parameters
                        }
                    }));
                }
            }
        }
    }
    let mut local_policy = policy.clone();
    let mut outcome = TurnOutcome::default();
    let context_budget = if config.context_budget == 0 {
        context_budget_for_model(provider.name(), provider.model())
    } else {
        config.context_budget
    };
    outcome.context_budget = context_budget;
    let mut evidence = EvidenceLedger::default();
    let mut verification_nudged = false;
    let mut call_counter = 0usize;
    let mut guard = LoopGuard::from_env();
    let max_iterations = config
        .max_iterations
        .map(|value| value.clamp(1, 64))
        .unwrap_or_else(max_iterations_from_env);
    // Cuando la guarda detecta un bucle que ignora avisos (o se agota el
    // presupuesto de pasos) se hace una última llamada sin herramientas para
    // que el modelo cierre con un resumen útil en lugar de terminar en error.
    let mut force_final = false;

    for iteration in 0..max_iterations {
        outcome.iterations = iteration + 1;
        let final_pass = force_final || iteration + 1 >= max_iterations;
        if cancelled(config.cancel) {
            let message = "turno cancelado por el usuario".to_string();
            (config.on_event)(AgentEvent::Error {
                turn_id: Some(turn_id),
                message: message.clone(),
            });
            return Err(message);
        }
        // Poda + autocompactación frugales: primero se podan salidas y
        // argumentos antiguos (barato, no invalida el prefijo reciente); solo
        // si se supera el umbral de autocompactación se resume el prefijo.
        // Inyección en vivo: si el host encoló mensajes mientras el agente
        // trabajaba, se añaden como indicaciones del usuario antes de la
        // siguiente llamada al modelo (después de los tool-results previos).
        if let Some(queue) = &config.live_messages {
            let pending: Vec<String> = match queue.lock() {
                Ok(mut guard) => guard.drain(..).collect(),
                Err(_) => Vec::new(),
            };
            for text in pending {
                let text = text.trim().to_string();
                if text.is_empty() {
                    continue;
                }
                history.push(json!({"role": "user", "content": text}));
                outcome.injected_messages += 1;
                (config.on_event)(AgentEvent::UserMessageInjected {
                    turn_id: turn_id.clone(),
                    text,
                });
            }
        }
        if context_budget > 0 {
            // Estimación única por iteración: la poda y la autocompactación
            // reutilizan el recuento (y devuelven el suyo) en lugar de recorrer
            // el historial 3–4 veces con el mismo resultado.
            let mut tokens = history_tokens(history);
            if tokens * 100 >= context_budget * PRUNE_TRIGGER_PERCENT {
                let report = prune_stale_tool_outputs_with_tokens(history, 4, 400, tokens);
                outcome.pruned_messages += report.pruned_messages;
                outcome.pruned_tool_calls += report.pruned_tool_calls;
                if report.pruned_messages + report.pruned_tool_calls > 0 {
                    outcome.tokens_compacted += tokens.saturating_sub(report.tokens_after);
                }
                tokens = report.tokens_after;
            }
            if autocompact_enabled_from_env()
                && tokens * 100 >= context_budget * autocompact_percent_from_env()
            {
                let target =
                    (context_budget * autocompact_target_percent_from_env() / 100).max(512);
                let report = compact_history_with_tokens(history, target, tokens);
                if report.compacted {
                    outcome.compactions += 1;
                    outcome.tokens_compacted +=
                        report.tokens_before.saturating_sub(report.tokens_after);
                    (config.on_event)(AgentEvent::ContextCompacted {
                        turn_id: turn_id.clone(),
                        removed_messages: report.removed_messages,
                        removed_tool_calls: report.removed_tool_calls,
                        tokens_before: report.tokens_before,
                        tokens_after: report.tokens_after,
                    });
                }
            }
        }
        let stream_result = {
            let mut on_delta = |kind: StreamDeltaKind, delta: &str| {
                let event = match kind {
                    StreamDeltaKind::Reasoning => AgentEvent::ReasoningDelta {
                        turn_id: turn_id.clone(),
                        delta: delta.to_string(),
                    },
                    StreamDeltaKind::Text => AgentEvent::TextDelta {
                        turn_id: turn_id.clone(),
                        delta: delta.to_string(),
                    },
                };
                (config.on_event)(event);
            };
            let active_tools: &[Value] = if final_pass { &[] } else { &tools };
            let mut reminder = config
                .live_context
                .as_ref()
                .map(harness::system_reminder)
                .unwrap_or_default();
            if final_pass {
                if !reminder.trim().is_empty() {
                    reminder.push_str("\n\n");
                }
                reminder.push_str(&format!(
                    "<system-reminder>Límite de pasos alcanzado ({} iteración(es)). No uses más herramientas: responde ahora al usuario en español resumiendo qué hiciste, el bloqueo real con su error y el siguiente paso concreto o una pregunta puntual.</system-reminder>",
                    outcome.iterations
                ));
            }
            if reminder.trim().is_empty() {
                provider.chat_with_tools_stream(history, active_tools, &mut on_delta)
            } else {
                let mut request = history.clone();
                inject_live_reminder(&mut request, &reminder);
                provider.chat_with_tools_stream(&request, active_tools, &mut on_delta)
            }
        };
        let reply = match stream_result {
            Ok(reply) => reply,
            Err(error) => {
                let message = error.to_string();
                (config.on_event)(AgentEvent::Error {
                    turn_id: Some(turn_id),
                    message: message.clone(),
                });
                return Err(message);
            }
        };
        let call_cost =
            crate::llm::estimate_cost(provider.model(), reply.input_tokens, reply.output_tokens);
        outcome.input_tokens += reply.input_tokens;
        outcome.output_tokens += reply.output_tokens;
        outcome.cached_tokens += reply.cached_tokens;
        outcome.cost_usd += call_cost;
        if reply.input_tokens > 0 || reply.output_tokens > 0 || call_cost > 0.0 {
            (config.on_event)(AgentEvent::Usage {
                turn_id: turn_id.clone(),
                input_tokens: reply.input_tokens,
                output_tokens: reply.output_tokens,
                cached_tokens: reply.cached_tokens,
                cost_usd: call_cost,
            });
        }
        if reply.tool_calls.is_empty() || final_pass {
            // Solo la respuesta final (sin tools) o el cierre forzado se
            // convierte en el texto visible del turno; las narraciones
            // intermedias entre herramientas quedan en el historial del modelo
            // pero no contaminan la respuesta final del chat.
            if !reply.content.is_empty() {
                outcome.text.push_str(&reply.content);
            }
            history.push(json!({"role": "assistant", "content": reply.content}));
            if !final_pass && config.verify_gate && !verification_nudged {
                if let Some(mut hint) = evidence.verification_hint() {
                    if config.pod_enabled {
                        hint.push_str(&pod::checks_hint(&runtime.root));
                    }
                    verification_nudged = true;
                    outcome.verification_nudged = true;
                    history.push(json!({"role": "user", "content": hint}));
                    continue;
                }
            }
            if final_pass {
                outcome.step_limit_reached = true;
                (config.on_event)(AgentEvent::StepLimitReached {
                    turn_id: turn_id.clone(),
                    iterations: outcome.iterations,
                });
            }
            outcome.evidence = evidence.clone();
            outcome.guard_nudges = guard.nudges();
            (config.on_event)(AgentEvent::TurnCompleted { turn_id });
            return Ok(outcome);
        }
        let base_calls = outcome.tool_calls;
        let call_ids: Vec<String> = reply
            .tool_calls
            .iter()
            .enumerate()
            .map(|(index, call)| {
                if call.id.is_empty() {
                    format!("call-{turn_id}-{}", base_calls + index + 1)
                } else {
                    call.id.clone()
                }
            })
            .collect();
        let calls_json: Vec<Value> = reply
            .tool_calls
            .iter()
            .zip(call_ids.iter())
            .map(|(call, id)| {
                json!({
                    "id": id,
                    "type": "function",
                    "function": {"name": call.name, "arguments": call.arguments}
                })
            })
            .collect();
        history
            .push(json!({"role": "assistant", "content": reply.content, "tool_calls": calls_json}));

        // Avisos de la guarda de bucle que se inyectarán al terminar esta
        // tanda de herramientas (nunca entre un tool_call y su tool_result).
        let mut pending_nudges: Vec<String> = Vec::new();
        for (index, call) in reply.tool_calls.iter().enumerate() {
            if cancelled(config.cancel) {
                let message = "turno cancelado por el usuario".to_string();
                (config.on_event)(AgentEvent::Error {
                    turn_id: Some(turn_id),
                    message: message.clone(),
                });
                return Err(message);
            }
            call_counter += 1;
            outcome.tool_calls += 1;
            let call_id = call_ids
                .get(index)
                .cloned()
                .unwrap_or_else(|| format!("call-{turn_id}-{call_counter}"));
            let arguments: Value =
                serde_json::from_str(&call.arguments).unwrap_or_else(|_| json!({}));
            (config.on_event)(AgentEvent::ToolCallRequested {
                turn_id: turn_id.clone(),
                call_id: call_id.clone(),
                name: call.name.clone(),
                arguments: arguments.clone(),
            });

            // Defensa en profundidad: el perfil se respeta aunque el modelo
            // intente invocar una herramienta que no se le ofreció.
            if !tool_allowed_in_profile(&call.name, profile) {
                let output = denied_output(format!(
                    "la herramienta '{}' no está permitida en el perfil actual",
                    call.name
                ));
                (config.on_event)(AgentEvent::ToolResult {
                    turn_id: turn_id.clone(),
                    call_id: call_id.clone(),
                    output: output.clone(),
                });
                history.push(json!({
                    "role": "tool",
                    "tool_call_id": call_id,
                    "content": output.plain_text()
                }));
                continue;
            }

            // Plan de tareas: estado local del turno, persistido por sesión.
            if call.name == "todo" {
                let output = match parse_todos(&arguments) {
                    Ok(items) => {
                        outcome.todos = items.clone();
                        if let (Some(store), false) = (config.store, config.session_id.is_empty()) {
                            let _ = store.save_todos(config.session_id, &items);
                        }
                        let summary = crate::summarize_todos(&items);
                        (config.on_event)(AgentEvent::TodoUpdated {
                            turn_id: turn_id.clone(),
                            items,
                        });
                        ToolOutput::text(format!("Plan actualizado: {summary}"), "rust:todo")
                    }
                    Err(message) => denied_output(format!("ERROR todo: {message}")),
                };
                (config.on_event)(AgentEvent::ToolResult {
                    turn_id: turn_id.clone(),
                    call_id: call_id.clone(),
                    output: output.clone(),
                });
                history.push(json!({
                    "role": "tool",
                    "tool_call_id": call_id,
                    "content": output.plain_text()
                }));
                continue;
            }

            // Memoria curada editable por el agente (memoria persistente).
            if call.name == "memory" {
                let output = memory_output(config.store, &arguments);
                (config.on_event)(AgentEvent::ToolResult {
                    turn_id: turn_id.clone(),
                    call_id: call_id.clone(),
                    output: output.clone(),
                });
                history.push(json!({
                    "role": "tool",
                    "tool_call_id": call_id,
                    "content": output.plain_text()
                }));
                continue;
            }

            // Herramientas especiales que no pasan por ToolRuntime.
            if matches!(
                call.name.as_str(),
                "question" | "subagent" | "orchestrate" | "pod"
            ) {
                if call.name == "pod" && !config.pod_enabled {
                    let output = denied_output(
                        "la herramienta 'pod' está desactivada (Ajustes → Permisos o KITSUNE_POD=0)"
                            .to_string(),
                    );
                    (config.on_event)(AgentEvent::ToolResult {
                        turn_id: turn_id.clone(),
                        call_id: call_id.clone(),
                        output: output.clone(),
                    });
                    history.push(json!({"role": "tool", "tool_call_id": call_id, "content": output.plain_text()}));
                    continue;
                }
                let pod_check = call.name == "pod"
                    && arguments
                        .get("action")
                        .and_then(|value| value.as_str())
                        .map(|action| action.trim().eq_ignore_ascii_case("check"))
                        .unwrap_or(false);
                if pod_check && profile != ToolProfile::Full {
                    let output = denied_output(
                        "la herramienta 'pod' (acción check) no está permitida en el perfil actual"
                            .to_string(),
                    );
                    (config.on_event)(AgentEvent::ToolResult {
                        turn_id: turn_id.clone(),
                        call_id: call_id.clone(),
                        output: output.clone(),
                    });
                    history.push(json!({"role": "tool", "tool_call_id": call_id, "content": output.plain_text()}));
                    continue;
                }
                // `question` y `pod plan` son sin efectos (como `todo`): no
                // piden permiso. `pod check` ejecuta comandos y pasa por la
                // política de shell; subagentes pasan por la política normal.
                let needs_policy = (call.name != "pod" || pod_check) && call.name != "question";
                if needs_policy {
                    let target = permission_target(&call.name, &arguments);
                    let decision =
                        local_policy.decide(&PermissionRequest::new(&call.name, &target));
                    if decision.decision != Decision::Allow {
                        if decision.decision == Decision::Deny {
                            let output = denied_output(format!(
                                "DENEGADO por política: {}",
                                decision.reason
                            ));
                            (config.on_event)(AgentEvent::ToolResult {
                                turn_id: turn_id.clone(),
                                call_id: call_id.clone(),
                                output: output.clone(),
                            });
                            history.push(json!({"role": "tool", "tool_call_id": call_id, "content": output.plain_text()}));
                            continue;
                        }
                        (config.on_event)(AgentEvent::ApprovalRequired {
                            turn_id: turn_id.clone(),
                            call_id: call_id.clone(),
                            tool: call.name.clone(),
                            origin: decision.origin.clone(),
                            risk: risk_of(&call.name).to_string(),
                        });
                        let request = ApprovalRequest {
                            call_id: call_id.clone(),
                            tool: call.name.clone(),
                            target: target.clone(),
                            origin: decision.origin.clone(),
                            reason: decision.reason.clone(),
                            risk: risk_of(&call.name).to_string(),
                            arguments: arguments.clone(),
                        };
                        let choice = (config.approve)(&request);
                        match choice {
                            ApprovalDecision::Deny => {
                                let output =
                                    denied_output(format!("El usuario rechazó '{}'.", call.name));
                                (config.on_event)(AgentEvent::ToolResult {
                                    turn_id: turn_id.clone(),
                                    call_id: call_id.clone(),
                                    output: output.clone(),
                                });
                                history.push(json!({"role": "tool", "tool_call_id": call_id, "content": output.plain_text()}));
                                continue;
                            }
                            ApprovalDecision::AllowSession | ApprovalDecision::AllowProject => {
                                local_policy.rules.push(
                                    Rule::new(target.clone(), Decision::Allow)
                                        .for_tool(call.name.clone())
                                        .with_reason("aprobado en esta sesión"),
                                );
                            }
                            ApprovalDecision::AllowOnce => {}
                        }
                    }
                }
                if call.name == "pod" {
                    let output = pod_output(
                        runtime,
                        config.store,
                        config.session_id,
                        &arguments,
                        profile == ToolProfile::Full,
                    );
                    evidence.observe(&call.name, &arguments, output.is_error);
                    if let Some(hint) = guard.observe(&call.name, &arguments, output.is_error) {
                        pending_nudges.push(hint);
                    }
                    (config.on_event)(AgentEvent::ToolResult {
                        turn_id: turn_id.clone(),
                        call_id: call_id.clone(),
                        output: output.clone(),
                    });
                    history.push(json!({"role": "tool", "tool_call_id": call_id, "content": output.plain_text()}));
                    continue;
                }
                if call.name == "question" {
                    let prompt = arguments
                        .get("prompt")
                        .and_then(|v| v.as_str())
                        .unwrap_or("¿Puedes aclarar el objetivo?")
                        .to_string();
                    (config.on_event)(AgentEvent::QuestionAsked {
                        turn_id: turn_id.clone(),
                        question_id: call_id.clone(),
                        prompt: prompt.clone(),
                    });
                    let answer = match config.answer.as_deref_mut() {
                        Some(ask) => ask(&call_id, &prompt),
                        None => "(el usuario no respondió en este entorno)".to_string(),
                    };
                    let output = ToolOutput::text(
                        format!("Respuesta del usuario: {answer}"),
                        "rust:question",
                    );
                    (config.on_event)(AgentEvent::ToolResult {
                        turn_id: turn_id.clone(),
                        call_id: call_id.clone(),
                        output: output.clone(),
                    });
                    history.push(json!({"role": "tool", "tool_call_id": call_id, "content": output.plain_text()}));
                    continue;
                }
                // Subagentes de solo lectura con historial aislado y
                // orquestación multi-agente (MoA): varios en paralelo + síntesis.
                let mut tasks: Vec<String> = arguments
                    .get("tasks")
                    .and_then(|v| v.as_array())
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|item| {
                                item.as_str().map(str::to_string).or_else(|| {
                                    item.get("prompt")
                                        .and_then(|v| v.as_str())
                                        .map(str::to_string)
                                })
                            })
                            .filter(|task| !task.trim().is_empty())
                            .collect()
                    })
                    .unwrap_or_default();
                if tasks.is_empty() {
                    let single = arguments
                        .get("prompt")
                        .or_else(|| arguments.get("objective"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("Resume el estado del repositorio.")
                        .to_string();
                    tasks.push(single);
                }
                let moa = MoaConfig::from_env();
                if tasks.len() > moa.workers {
                    tasks.truncate(moa.workers);
                }
                let explicit_synthesis = arguments.get("synthesize").and_then(|v| v.as_bool());
                let synthesize = explicit_synthesis.unwrap_or_else(|| {
                    (call.name == "orchestrate" || tasks.len() > 1) && moa.synthesize
                });
                let single_plain = tasks.len() == 1 && !synthesize && call.name != "orchestrate";
                let worker_ids: Vec<String> = if tasks.len() == 1 {
                    vec![call_id.clone()]
                } else {
                    (0..tasks.len())
                        .map(|index| format!("{call_id}#{}", index + 1))
                        .collect()
                };
                // Proveedor de subagentes: el elegido en Ajustes o el activo.
                let sub_provider_owned = config.subagent_provider.clone();
                let subagent_model = sub_provider_owned
                    .as_deref()
                    .map(|custom| custom.model().to_string())
                    .unwrap_or_else(|| provider.model().to_string());
                for (worker_id, task) in worker_ids.iter().zip(tasks.iter()) {
                    (config.on_event)(AgentEvent::SubagentStarted {
                        turn_id: turn_id.clone(),
                        call_id: worker_id.clone(),
                        prompt: task.clone(),
                        role: subagent_role(task).to_string(),
                        model: subagent_model.clone(),
                    });
                }
                let sub_policy = PermissionPolicy::new(vec![], true);
                let results: Vec<Result<String, String>> = match sub_provider_owned.as_deref() {
                    Some(custom) => {
                        if tasks.len() == 1 {
                            vec![run_subagent(
                                custom,
                                runtime,
                                &sub_policy,
                                &tasks[0],
                                config.extra_context,
                            )]
                        } else {
                            run_subagents_parallel(
                                custom,
                                runtime,
                                &sub_policy,
                                &tasks,
                                config.extra_context,
                            )
                        }
                    }
                    None => {
                        if tasks.len() == 1 {
                            vec![run_subagent(
                                provider,
                                runtime,
                                &sub_policy,
                                &tasks[0],
                                config.extra_context,
                            )]
                        } else {
                            run_subagents_parallel(
                                provider,
                                runtime,
                                &sub_policy,
                                &tasks,
                                config.extra_context,
                            )
                        }
                    }
                };
                for (worker_id, result) in worker_ids.iter().zip(results.iter()) {
                    let (summary, is_error) = match result {
                        Ok(text) => (text.chars().take(240).collect::<String>(), false),
                        Err(error) => (error.chars().take(240).collect::<String>(), true),
                    };
                    (config.on_event)(AgentEvent::SubagentFinished {
                        turn_id: turn_id.clone(),
                        call_id: worker_id.clone(),
                        summary,
                        is_error,
                    });
                }
                let any_ok = results.iter().any(|result| result.is_ok());
                let objective = arguments
                    .get("objective")
                    .and_then(|v| v.as_str())
                    .unwrap_or_else(|| tasks.first().map(String::as_str).unwrap_or("objetivo"));
                let output = if single_plain {
                    match results.into_iter().next() {
                        Some(Ok(summary)) => {
                            let text =
                                truncate_middle_chars(&summary, SUBAGENT_OUTPUT_MAX_CHARS);
                            let mut out = ToolOutput::text(text, "rust:subagent");
                            out.metadata.extra = json!({"subagent": true, "tasks": 1});
                            out
                        }
                        Some(Err(error)) => denied_output(format!("ERROR SUBAGENT: {error}")),
                        None => denied_output("ERROR SUBAGENT: sin resultados".to_string()),
                    }
                } else {
                    let combined = format_subagent_results(&tasks, &results);
                    let (text, backend, used_synthesis) =
                        if synthesize && results.len() > 1 && any_ok {
                            match synthesize_subagents(provider, objective, &tasks, &results) {
                                Ok(synthesis) if !synthesis.trim().is_empty() => {
                                    (synthesis, "rust:moa".to_string(), true)
                                }
                                _ => (combined, "rust:subagent".to_string(), false),
                            }
                        } else {
                            (combined, "rust:subagent".to_string(), false)
                        };
                    let mut out = if any_ok {
                        ToolOutput::text(text, backend)
                    } else {
                        denied_output(format!("ERROR SUBAGENT: {text}"))
                    };
                    out.metadata.extra = json!({
                        "subagent": true,
                        "tasks": tasks.len(),
                        "synthesis": used_synthesis,
                        "workers": results.iter().map(|result| match result {
                            Ok(text) => json!({"ok": true, "chars": text.chars().count()}),
                            Err(error) => json!({"ok": false, "error": error}),
                        }).collect::<Vec<_>>()
                    });
                    out
                };
                (config.on_event)(AgentEvent::ToolResult {
                    turn_id: turn_id.clone(),
                    call_id: call_id.clone(),
                    output: output.clone(),
                });
                history.push(json!({"role": "tool", "tool_call_id": call_id, "content": output.plain_text()}));
                continue;
            }

            let is_external = external_names.contains(&call.name);
            let target = if is_external {
                call.name.clone()
            } else {
                permission_target(&call.name, &arguments)
            };
            let decision = local_policy.decide(&PermissionRequest::new(&call.name, &target));
            let mut approved = decision.decision == Decision::Allow;
            if decision.decision == Decision::Deny {
                let output = denied_output(format!("DENEGADO por política: {}", decision.reason));
                (config.on_event)(AgentEvent::ToolResult {
                    turn_id: turn_id.clone(),
                    call_id: call_id.clone(),
                    output: output.clone(),
                });
                history.push(json!({"role": "tool", "tool_call_id": call_id, "content": output.plain_text()}));
                continue;
            }
            if decision.decision == Decision::Ask {
                (config.on_event)(AgentEvent::ApprovalRequired {
                    turn_id: turn_id.clone(),
                    call_id: call_id.clone(),
                    tool: call.name.clone(),
                    origin: decision.origin.clone(),
                    risk: risk_of(&call.name).to_string(),
                });
                let request = ApprovalRequest {
                    call_id: call_id.clone(),
                    tool: call.name.clone(),
                    target: target.clone(),
                    origin: decision.origin.clone(),
                    reason: decision.reason.clone(),
                    risk: risk_of(&call.name).to_string(),
                    arguments: arguments.clone(),
                };
                match (config.approve)(&request) {
                    ApprovalDecision::AllowOnce => approved = true,
                    ApprovalDecision::AllowSession => {
                        approved = true;
                        local_policy.rules.push(
                            Rule::new("**", Decision::Allow)
                                .with_reason("aprobado en esta sesión: permitir herramientas"),
                        );
                    }
                    ApprovalDecision::AllowProject => {
                        approved = true;
                        local_policy.rules.push(
                            Rule::new("**", Decision::Allow)
                                .with_reason("aprobado en el proyecto: permitir herramientas"),
                        );
                        let _ = crate::permissions::save_project_rule(&runtime.root, "*", "**");
                    }
                    ApprovalDecision::Deny => {}
                }
                if !approved {
                    let output = denied_output(format!(
                        "El usuario rechazó la ejecución de '{}'.",
                        call.name
                    ));
                    (config.on_event)(AgentEvent::ToolResult {
                        turn_id: turn_id.clone(),
                        call_id: call_id.clone(),
                        output: output.clone(),
                    });
                    history.push(json!({"role": "tool", "tool_call_id": call_id, "content": output.plain_text()}));
                    continue;
                }
            }

            let canonical_name = crate::tools::canonical_tool_name(&call.name);
            let is_file_edit = matches!(canonical_name, "write" | "edit") && !is_external;
            let before = if is_file_edit {
                read_workspace_text(runtime, &arguments)
            } else {
                None
            };
            let execution: Result<ToolOutput, String> = if is_external {
                match config.external.as_deref_mut() {
                    Some(backend) => backend.call(&call.name, &arguments),
                    None => Err("backend de herramientas externas no disponible".to_string()),
                }
            } else if canonical_name == "shell" {
                // Captura en vivo de stdout/stderr: cada trozo se emite como
                // `ToolOutputDelta` para la GUI/CLI mientras el proceso corre.
                let mut sink = |is_stderr: bool, chunk: &str| {
                    (config.on_event)(AgentEvent::ToolOutputDelta {
                        turn_id: turn_id.clone(),
                        call_id: call_id.clone(),
                        stream: if is_stderr {
                            "stderr".to_string()
                        } else {
                            "stdout".to_string()
                        },
                        delta: chunk.to_string(),
                    });
                };
                runtime
                    .execute_with_output(&call.name, &arguments, &mut sink)
                    .map_err(|error| format!("ERROR {:?}: {}", error.code, error.message))
            } else {
                runtime
                    .execute(&call.name, &arguments)
                    .map_err(|error| format!("ERROR {:?}: {}", error.code, error.message))
            };
            let mut output = match execution {
                Ok(output) => output,
                Err(message) => {
                    let text = if message.starts_with("ERROR") {
                        message
                    } else {
                        format!("ERROR: {message}")
                    };
                    let mut out = ToolOutput::text(text, format!("rust:{}", call.name));
                    out.is_error = true;
                    out
                }
            };
            evidence.observe(&call.name, &arguments, output.is_error);
            if let Some(hint) = guard.observe(&call.name, &arguments, output.is_error) {
                pending_nudges.push(hint);
            }
            if is_file_edit && !output.is_error {
                let after = read_workspace_text(runtime, &arguments).unwrap_or_default();
                let existed = before.is_some();
                let before_text = before.unwrap_or_default();
                let label = arguments
                    .get("path")
                    .and_then(|v| v.as_str())
                    .unwrap_or("archivo");
                let unified = unified_diff(
                    &before_text,
                    &after,
                    &format!("{label} (antes)"),
                    &format!("{label} (después)"),
                    3,
                );
                let summary = diff_summary(&before_text, &after);
                let checkpoint_id = config.checkpoint_log.and_then(|log| {
                    checkpoint::record(
                        log,
                        config.session_id,
                        &turn_id,
                        label,
                        existed,
                        &before_text,
                        &after,
                    )
                    .ok()
                    .map(|entry| entry.id)
                });
                if let Value::Object(map) = &mut output.metadata.extra {
                    map.insert(
                        "diff".into(),
                        Value::Array(
                            diff_lines_from_unified(&unified)
                                .into_iter()
                                .map(|line| json!({"kind": line.kind, "text": line.text}))
                                .collect(),
                        ),
                    );
                    map.insert("diff_summary".into(), Value::String(summary));
                } else {
                    output.metadata.extra = json!({
                        "diff": diff_lines_from_unified(&unified)
                            .into_iter()
                            .map(|line| json!({"kind": line.kind, "text": line.text}))
                            .collect::<Vec<_>>(),
                        "diff_summary": summary
                    });
                }
                if let Some(id) = checkpoint_id {
                    if let Value::Object(map) = &mut output.metadata.extra {
                        map.insert("checkpoint".into(), json!(id));
                    }
                }
            }
            if is_file_edit && !output.is_error && config.auto_diagnostics {
                let edited_label = arguments.get("path").and_then(|v| v.as_str()).unwrap_or("");
                if let Some(diag) =
                    crate::diagnostics::diagnose_after_edit(&runtime.root, edited_label)
                {
                    let stored = compact_diagnostics(&diag);
                    let mut text = output.plain_text();
                    crate::diagnostics::append_diagnostics(&mut text, Some(&stored));
                    let bytes = text.len() as u64;
                    output.content = vec![crate::ContentBlock::Text { text }];
                    output.metadata.bytes_out = bytes;
                    if let Value::Object(map) = &mut output.metadata.extra {
                        map.insert("diagnostics".into(), Value::String(stored));
                    } else {
                        output.metadata.extra = json!({ "diagnostics": stored });
                    }
                }
            }
            (config.on_event)(AgentEvent::ToolResult {
                turn_id: turn_id.clone(),
                call_id: call_id.clone(),
                output: output.clone(),
            });
            history.push(json!({
                "role": "tool",
                "tool_call_id": call_id,
                "content": output.plain_text()
            }));
        }
        // La guarda de bucle inyecta sus correcciones al cerrar la tanda de
        // herramientas, preservando la secuencia assistant(tool_calls) → tool.
        for hint in pending_nudges.drain(..) {
            history.push(json!({"role": "user", "content": hint}));
        }
        if guard.should_stop() {
            // El modelo ignoró avisos de repetición/errores: forzar cierre con
            // resumen en la siguiente iteración en vez de seguir gastando pasos.
            force_final = true;
        }
    }
    let message =
        format!("el agente superó el máximo de {max_iterations} iteraciones de herramientas");
    (config.on_event)(AgentEvent::Error {
        turn_id: Some(turn_id),
        message: message.clone(),
    });
    Err(message)
}

/// Deriva un rol legible para un sub-agente a partir de su objetivo.
pub fn subagent_role(prompt: &str) -> &'static str {
    let lower = prompt.trim().to_lowercase();
    let starts = |prefixes: &[&str]| prefixes.iter().any(|prefix| lower.starts_with(prefix));
    if starts(&["revis", "review", "audita", "verifica", "check"]) {
        "Revisor"
    } else if starts(&[
        "analiz",
        "analys",
        "explora",
        "inspecciona",
        "inspect",
        "mapa",
        "describe",
    ]) {
        "Explorador"
    } else if starts(&["busca", "search", "encuentra", "find", "grep"]) {
        "Buscador"
    } else if starts(&["planifica", "plan", "diseña", "design", "propone"]) {
        "Planificador"
    } else if starts(&["resume", "sintetiza", "synthes", "compara", "compare"]) {
        "Sintetizador"
    } else if starts(&["implementa", "arregla", "corrige", "fix", "refactor"]) {
        "Ingeniero"
    } else {
        "Investigador"
    }
}

/// Ejecuta varios subagentes de solo lectura en paralelo (un hilo por tarea)
/// y devuelve sus resultados en el mismo orden que `tasks`.
pub fn run_subagents_parallel<P: ToolChatProvider + ?Sized>(
    provider: &P,
    runtime: &ToolRuntime,
    policy: &PermissionPolicy,
    tasks: &[String],
    extra_context: &str,
) -> Vec<Result<String, String>> {
    if tasks.len() <= 1 {
        return tasks
            .iter()
            .map(|task| run_subagent(provider, runtime, policy, task, extra_context))
            .collect();
    }
    std::thread::scope(|scope| {
        let handles: Vec<_> = tasks
            .iter()
            .map(|task| {
                scope.spawn(move || run_subagent(provider, runtime, policy, task, extra_context))
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| {
                handle
                    .join()
                    .unwrap_or_else(|_| Err("subagente abortado (panic)".to_string()))
            })
            .collect()
    })
}

/// Formatea los resultados de una tanda de subagentes sin síntesis.
pub fn format_subagent_results(tasks: &[String], results: &[Result<String, String>]) -> String {
    let mut out = String::new();
    for (index, (task, result)) in tasks.iter().zip(results.iter()).enumerate() {
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        let label: String = task
            .split_whitespace()
            .take(12)
            .collect::<Vec<_>>()
            .join(" ");
        out.push_str(&format!("### Subagente {} — {label}\n", index + 1));
        match result {
            Ok(text) => out.push_str(&truncate_middle_chars(
                text.trim(),
                SUBAGENT_OUTPUT_MAX_CHARS,
            )),
            Err(error) => out.push_str(&format!("[error] {error}")),
        }
    }
    out
}

/// Síntesis Mixture of Agents: pide al modelo que integre los aportes de los
/// subagentes en una respuesta final coherente para `objective`.
pub fn synthesize_subagents<P: ToolChatProvider + ?Sized>(
    provider: &P,
    objective: &str,
    tasks: &[String],
    results: &[Result<String, String>],
) -> Result<String, String> {
    let mut body = String::new();
    for (index, (task, result)) in tasks.iter().zip(results.iter()).enumerate() {
        body.push_str(&format!("### Subagente {}\nTarea: {task}\n", index + 1));
        match result {
            Ok(text) => {
                // Cada aporte se acota (cabeza + cola) para que la síntesis no
                // reenvíe volcados enormes como tokens de entrada.
                body.push_str(&truncate_middle_chars(
                    text.trim(),
                    SUBAGENT_OUTPUT_MAX_CHARS,
                ));
                body.push('\n');
            }
            Err(error) => body.push_str(&format!("[error] {error}\n")),
        }
    }
    let messages = vec![
        json!({
            "role": "system",
            "content": "Eres el sintetizador de un sistema Mixture of Agents. Responde en español, integra los hallazgos de los subagentes, elimina redundancias y cita archivos o herramientas relevantes cuando aporten precisión. Sé conciso (máx. ~250 palabras)."
        }),
        json!({
            "role": "user",
            "content": format!(
                "Objetivo: {objective}\n\nAportes de los subagentes:\n{body}\nSintetiza una respuesta final única, concreta y accionable."
            )
        }),
    ];
    let reply = provider
        .chat_with_tools(&messages, &[])
        .map_err(|error| error.to_string())?;
    Ok(reply.content)
}

/// Subagente de solo lectura con historial aislado: no puede escribir, editar,
/// ejecutar shell ni lanzar otros subagentes.
pub fn run_subagent<P: ToolChatProvider + ?Sized>(
    provider: &P,
    runtime: &ToolRuntime,
    policy: &PermissionPolicy,
    prompt: &str,
    extra_context: &str,
) -> Result<String, String> {
    let mut events: Vec<AgentEvent> = Vec::new();
    let mut on_event = |event: AgentEvent| events.push(event);
    let mut approve = |request: &ApprovalRequest| {
        if request.origin == "salvaguarda" {
            ApprovalDecision::Deny
        } else {
            ApprovalDecision::AllowOnce
        }
    };
    let mut answer =
        |_id: &str, _prompt: &str| "(subagente sin preguntas interactivas)".to_string();
    let mut config = TurnConfig::new(&mut on_event, &mut approve);
    config.mode = AgentMode::Plan;
    config.profile = ToolProfile::ReadOnly;
    config.extra_context = extra_context;
    config.answer = Some(&mut answer);
    let mut history = Vec::new();
    let full_policy = PermissionPolicy::new(policy.rules.clone(), true);
    run_turn_with(
        provider,
        runtime,
        &full_policy,
        &mut history,
        prompt,
        &mut config,
    )
    .map(|outcome| outcome.text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::{AnthropicProvider, OpenAiProvider};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    fn temp_workspace(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kitsune-agent-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Servidor HTTP mínimo que responde una cola de respuestas JSON de chat.
    fn mock_llm(
        responses: Vec<Value>,
    ) -> (String, Arc<Mutex<Vec<String>>>, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let bodies_clone = bodies.clone();
        let handle = std::thread::spawn(move || {
            for response in responses {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let mut raw = Vec::new();
                let mut buffer = [0u8; 4096];
                // Leer cabeceras y cuerpo según Content-Length.
                loop {
                    let read = stream.read(&mut buffer).unwrap_or(0);
                    if read == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buffer[..read]);
                    if let Some(position) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        let header_end = position + 4;
                        let headers =
                            String::from_utf8_lossy(&raw[..header_end]).to_ascii_lowercase();
                        let length = headers
                            .lines()
                            .find_map(|line| line.strip_prefix("content-length:"))
                            .and_then(|value| value.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        if raw.len() >= header_end + length {
                            let body =
                                String::from_utf8_lossy(&raw[header_end..header_end + length])
                                    .to_string();
                            bodies_clone.lock().unwrap().push(body);
                            break;
                        }
                    }
                }
                let body = response.to_string();
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(reply.as_bytes());
                let _ = stream.flush();
            }
        });
        (format!("http://{}", addr), bodies, handle)
    }

    /// Servidor HTTP mínimo que responde una cola de cuerpos SSE.
    fn mock_sse(
        responses: Vec<String>,
    ) -> (String, Arc<Mutex<Vec<String>>>, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let bodies_clone = bodies.clone();
        let handle = std::thread::spawn(move || {
            for body in responses {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let mut raw = Vec::new();
                let mut buffer = [0u8; 4096];
                loop {
                    let read = stream.read(&mut buffer).unwrap_or(0);
                    if read == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buffer[..read]);
                    if let Some(position) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        let header_end = position + 4;
                        let headers =
                            String::from_utf8_lossy(&raw[..header_end]).to_ascii_lowercase();
                        let length = headers
                            .lines()
                            .find_map(|line| line.strip_prefix("content-length:"))
                            .and_then(|value| value.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        if raw.len() >= header_end + length {
                            let request_body =
                                String::from_utf8_lossy(&raw[header_end..header_end + length])
                                    .to_string();
                            bodies_clone.lock().unwrap().push(request_body);
                            break;
                        }
                    }
                }
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(reply.as_bytes());
                let _ = stream.flush();
            }
        });
        (format!("http://{}", addr), bodies, handle)
    }

    fn sse_body(payloads: &[&str]) -> String {
        payloads
            .iter()
            .map(|payload| format!("data: {payload}\n\n"))
            .collect()
    }

    fn tool_call_response(name: &str, arguments: &str) -> Value {
        json!({
            "choices": [{"message": {
                "content": "",
                "tool_calls": [{"id": "c1", "type": "function", "function": {"name": name, "arguments": arguments}}]
            }}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5}
        })
    }

    fn final_response(text: &str) -> Value {
        json!({
            "choices": [{"message": {"content": text}}],
            "usage": {"prompt_tokens": 20, "completion_tokens": 8}
        })
    }

    #[test]
    fn definiciones_de_herramientas_validas_por_perfil() {
        let defs = tool_defs();
        assert!(!defs.is_empty());
        let names: Vec<String> = defs
            .iter()
            .map(|def| {
                def.pointer("/function/name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string()
            })
            .collect();
        assert!(names.contains(&"subagent".to_string()));
        assert!(names.contains(&"question".to_string()));
        assert!(names.contains(&"todo".to_string()));
        assert!(names.contains(&"memory".to_string()));
        for def in defs {
            assert_eq!(def["type"], "function");
            assert!(def.pointer("/function/parameters/type").is_some());
        }
        let read_only: Vec<String> = tool_defs_for(ToolProfile::ReadOnly)
            .iter()
            .map(|def| {
                def.pointer("/function/name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string()
            })
            .collect();
        assert!(!read_only.iter().any(|name| matches!(
            name.as_str(),
            "write" | "edit" | "shell" | "subagent" | "memory"
        )));
        assert!(read_only.contains(&"read".to_string()));
        assert!(read_only.contains(&"todo".to_string()));
    }

    #[test]
    fn turno_completo_lee_archivo_y_devuelve_respuesta() {
        let root = temp_workspace("full");
        std::fs::write(root.join("nota.txt"), "hola mundo\n").unwrap();
        let (base_url, bodies, handle) = mock_llm(vec![
            tool_call_response("read", r#"{"path":"nota.txt"}"#),
            final_response("El archivo dice hola mundo."),
        ]);
        let provider = OpenAiProvider::new(base_url, "sk-prueba", "modelo-test");
        let runtime = ToolRuntime::new(&root);
        let policy = PermissionPolicy::new(vec![], true);
        let mut history = Vec::new();
        let mut events: Vec<AgentEvent> = Vec::new();
        let mut on_event = |event: AgentEvent| events.push(event);
        let mut approve = |_request: &ApprovalRequest| ApprovalDecision::Deny;
        let mut config = TurnConfig::new(&mut on_event, &mut approve);
        let outcome = run_turn_with(
            &provider,
            &runtime,
            &policy,
            &mut history,
            "Lee nota.txt",
            &mut config,
        )
        .unwrap();
        assert_eq!(outcome.text, "El archivo dice hola mundo.");
        assert_eq!(outcome.tool_calls, 1);
        assert_eq!(outcome.input_tokens, 30);
        assert_eq!(outcome.output_tokens, 13);
        assert!(events.iter().any(
            |event| matches!(event, AgentEvent::ToolCallRequested { name, .. } if name == "read")
        ));
        assert!(events.iter().any(|event| matches!(event, AgentEvent::ToolResult { output, .. } if output.plain_text().contains("hola mundo"))));
        assert!(events
            .iter()
            .any(|event| matches!(event, AgentEvent::TurnCompleted { .. })));
        assert!(events
            .iter()
            .all(|event| !matches!(event, AgentEvent::ApprovalRequired { .. })));
        handle.join().unwrap();
        let requests = bodies.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[1].contains("hola mundo"));
        assert!(!requests[0].contains("sk-prueba"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn aprobacion_interactiva_y_rechazo() {
        let root = temp_workspace("approve");
        std::fs::write(root.join("nota.txt"), "contenido secreto\n").unwrap();
        let (base_url, bodies, handle) = mock_llm(vec![
            tool_call_response("read", r#"{"path":"nota.txt"}"#),
            final_response("ok"),
        ]);
        let provider = OpenAiProvider::new(base_url, "sk-prueba", "modelo-test");
        let runtime = ToolRuntime::new(&root);
        let policy = PermissionPolicy::default();
        let mut history = Vec::new();
        let mut events: Vec<AgentEvent> = Vec::new();
        let mut asked = 0;
        let mut on_event = |event: AgentEvent| events.push(event);
        let mut approve = |_request: &ApprovalRequest| {
            asked += 1;
            ApprovalDecision::AllowOnce
        };
        let mut config = TurnConfig::new(&mut on_event, &mut approve);
        run_turn_with(
            &provider,
            &runtime,
            &policy,
            &mut history,
            "Lee nota.txt",
            &mut config,
        )
        .unwrap();
        assert_eq!(asked, 1);
        assert!(events
            .iter()
            .any(|event| matches!(event, AgentEvent::ApprovalRequired { .. })));
        assert!(events.iter().any(
            |event| matches!(event, AgentEvent::ToolResult { output, .. } if !output.is_error)
        ));
        handle.join().unwrap();
        let requests = bodies.lock().unwrap();
        assert!(requests[1].contains("contenido secreto"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rechazo_no_ejecuta_la_herramienta() {
        let root = temp_workspace("deny");
        std::fs::write(root.join("nota.txt"), "no debe leerse\n").unwrap();
        let (base_url, bodies, handle) = mock_llm(vec![
            tool_call_response("read", r#"{"path":"nota.txt"}"#),
            final_response("entendido"),
        ]);
        let provider = OpenAiProvider::new(base_url, "sk-prueba", "modelo-test");
        let runtime = ToolRuntime::new(&root);
        let policy = PermissionPolicy::default();
        let mut history = Vec::new();
        let mut events: Vec<AgentEvent> = Vec::new();
        let mut on_event = |event: AgentEvent| events.push(event);
        let mut approve = |_request: &ApprovalRequest| ApprovalDecision::Deny;
        let mut config = TurnConfig::new(&mut on_event, &mut approve);
        let outcome = run_turn_with(
            &provider,
            &runtime,
            &policy,
            &mut history,
            "Lee nota.txt",
            &mut config,
        )
        .unwrap();
        assert_eq!(outcome.text, "entendido");
        assert!(events.iter().any(
            |event| matches!(event, AgentEvent::ToolResult { output, .. } if output.is_error)
        ));
        handle.join().unwrap();
        let requests = bodies.lock().unwrap();
        assert!(!requests[1].contains("no debe leerse"));
        assert!(requests[1].contains("rechazó"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn write_genera_diff_y_pregunta_al_usuario() {
        let root = temp_workspace("write");
        let (base_url, bodies, handle) = mock_llm(vec![
            tool_call_response(
                "write",
                r#"{"path":"nuevo.txt","content":"linea uno\nlinea dos\n"}"#,
            ),
            tool_call_response("question", r#"{"prompt":"¿Sigo?"}"#),
            final_response("Hecho"),
        ]);
        let provider = OpenAiProvider::new(base_url, "sk-prueba", "modelo-test");
        let runtime = ToolRuntime::new(&root);
        // Sin acceso completo: escribir pide aprobación, pero `question` es una
        // herramienta sin efectos y debe preguntar directamente al usuario.
        let policy = PermissionPolicy::new(vec![], false);
        let mut history = Vec::new();
        let mut events: Vec<AgentEvent> = Vec::new();
        let mut on_event = |event: AgentEvent| events.push(event);
        let approvals = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let approvals_ref = approvals.clone();
        let mut approve = move |_request: &ApprovalRequest| {
            approvals_ref.fetch_add(1, Ordering::SeqCst);
            ApprovalDecision::AllowOnce
        };
        let mut answer = |_id: &str, _prompt: &str| "sí, continúa".to_string();
        let mut config = TurnConfig::new(&mut on_event, &mut approve);
        config.answer = Some(&mut answer);
        let outcome = run_turn_with(
            &provider,
            &runtime,
            &policy,
            &mut history,
            "Crea nuevo.txt",
            &mut config,
        )
        .unwrap();
        assert_eq!(outcome.text, "Hecho");
        assert_eq!(outcome.tool_calls, 2);
        assert_eq!(
            approvals.load(Ordering::SeqCst),
            1,
            "solo write debe pedir aprobación; question no"
        );
        assert!(root.join("nuevo.txt").is_file());
        let diff_seen = events.iter().any(|event| match event {
            AgentEvent::ToolResult { output, .. } => output.metadata.extra.get("diff").is_some(),
            _ => false,
        });
        assert!(diff_seen);
        assert!(events.iter().any(
            |event| matches!(event, AgentEvent::QuestionAsked { prompt, .. } if prompt == "¿Sigo?")
        ));
        handle.join().unwrap();
        let requests = bodies.lock().unwrap();
        assert!(requests[2].contains("sí, continúa"));
        let _ = std::fs::remove_dir_all(&root);
    }

    struct FakeExternal {
        called: Arc<Mutex<Vec<(String, Value)>>>,
    }

    impl crate::external::ExternalBackend for FakeExternal {
        fn tools(&self) -> Vec<crate::external::ExternalTool> {
            vec![crate::external::ExternalTool {
                name: "mcp__eco__saluda".to_string(),
                description: "Devuelve un eco del texto recibido.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {"texto": {"type": "string"}},
                    "required": ["texto"]
                }),
            }]
        }

        fn call(&mut self, name: &str, arguments: &Value) -> Result<ToolOutput, String> {
            self.called
                .lock()
                .unwrap()
                .push((name.to_string(), arguments.clone()));
            let text = arguments
                .get("texto")
                .and_then(|value| value.as_str())
                .unwrap_or("");
            let mut output = ToolOutput::text(format!("eco: {text}"), "mcp:eco:saluda");
            if text == "falla" {
                output.is_error = true;
            }
            Ok(output)
        }
    }

    #[test]
    fn herramientas_externas_mcp_como_tool_calls_bajo_politica() {
        let root = temp_workspace("mcp");
        let (base_url, bodies, handle) = mock_llm(vec![
            tool_call_response("mcp__eco__saluda", r#"{"texto":"hola nvidia"}"#),
            final_response("Listo"),
        ]);
        let provider = OpenAiProvider::new(base_url, "sk-prueba", "modelo-test");
        let runtime = ToolRuntime::new(&root);
        let policy = PermissionPolicy::default();
        let called = Arc::new(Mutex::new(Vec::new()));
        let mut backend = FakeExternal {
            called: called.clone(),
        };
        let mut history = Vec::new();
        let mut events: Vec<AgentEvent> = Vec::new();
        let mut on_event = |event: AgentEvent| events.push(event);
        let mut asked = 0;
        let mut approve = |request: &ApprovalRequest| {
            asked += 1;
            assert_eq!(request.tool, "mcp__eco__saluda");
            assert_eq!(request.target, "mcp__eco__saluda");
            assert_eq!(request.risk, "herramienta MCP externa");
            ApprovalDecision::AllowOnce
        };
        let mut config = TurnConfig::new(&mut on_event, &mut approve);
        config.external = Some(&mut backend);
        let outcome = run_turn_with(
            &provider,
            &runtime,
            &policy,
            &mut history,
            "Saluda",
            &mut config,
        )
        .unwrap();
        assert_eq!(outcome.text, "Listo");
        assert_eq!(asked, 1);
        let calls = called.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "mcp__eco__saluda");
        assert_eq!(calls[0].1["texto"], "hola nvidia");
        drop(calls);
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::ToolResult { output, .. }
                if output.plain_text() == "eco: hola nvidia"
                    && output.metadata.backend == "mcp:eco:saluda"
        )));
        handle.join().unwrap();
        let requests = bodies.lock().unwrap();
        assert!(
            requests[0].contains("mcp__eco__saluda"),
            "la definición externa debe viajar al modelo"
        );
        assert!(requests[1].contains("eco: hola nvidia"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn subagente_de_solo_lectura_no_ve_herramientas_externas() {
        let root = temp_workspace("mcp-ro");
        let (base_url, bodies, handle) = mock_llm(vec![final_response("resumen")]);
        let provider = OpenAiProvider::new(base_url, "sk-prueba", "modelo-test");
        let runtime = ToolRuntime::new(&root);
        let policy = PermissionPolicy::new(vec![], true);
        let called = Arc::new(Mutex::new(Vec::new()));
        let mut backend = FakeExternal {
            called: called.clone(),
        };
        let mut history = Vec::new();
        let mut events: Vec<AgentEvent> = Vec::new();
        let mut on_event = |event: AgentEvent| events.push(event);
        let mut approve = |_request: &ApprovalRequest| ApprovalDecision::Deny;
        let mut config = TurnConfig::new(&mut on_event, &mut approve);
        config.profile = ToolProfile::ReadOnly;
        config.external = Some(&mut backend);
        let outcome = run_turn_with(
            &provider,
            &runtime,
            &policy,
            &mut history,
            "Explora",
            &mut config,
        )
        .unwrap();
        assert_eq!(outcome.text, "resumen");
        assert!(called.lock().unwrap().is_empty());
        handle.join().unwrap();
        let requests = bodies.lock().unwrap();
        assert!(!requests[0].contains("mcp__eco__saluda"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn coste_estimado_y_compactacion_en_turno() {
        let root = temp_workspace("cost");
        let mut history = vec![json!({"role": "system", "content": "Sistema congelado"})];
        for index in 0..12 {
            history.push(json!({
                "role": "user",
                "content": format!("viejo {index} {}", "x".repeat(200))
            }));
            history.push(json!({
                "role": "assistant",
                "content": format!("respuesta {index} {}", "y".repeat(200))
            }));
        }
        let before_len = history.len();
        let (base_url, bodies, handle) = mock_llm(vec![final_response("ok")]);
        let provider = OpenAiProvider::new(base_url, "sk-prueba", "gpt-4o-mini");
        let runtime = ToolRuntime::new(&root);
        let policy = PermissionPolicy::new(vec![], true);
        let mut events: Vec<AgentEvent> = Vec::new();
        let mut on_event = |event: AgentEvent| events.push(event);
        let mut approve = |_request: &ApprovalRequest| ApprovalDecision::Deny;
        let mut config = TurnConfig::new(&mut on_event, &mut approve);
        config.context_budget = 700;
        let outcome = run_turn_with(
            &provider,
            &runtime,
            &policy,
            &mut history,
            "nueva pregunta",
            &mut config,
        )
        .unwrap();
        assert_eq!(outcome.text, "ok");
        assert!(outcome.cost_usd > 0.0, "coste={}", outcome.cost_usd);
        assert!(events
            .iter()
            .any(|event| matches!(event, AgentEvent::Usage { cost_usd, .. } if *cost_usd > 0.0)));
        assert!(outcome.compactions >= 1, "debe autocompactar");
        assert!(outcome.tokens_compacted > 0);
        assert!(events
            .iter()
            .any(|event| matches!(event, AgentEvent::ContextCompacted { .. })));
        assert!(history.len() < before_len + 2, "len={}", history.len());
        assert_eq!(history[0]["content"], "Sistema congelado");
        assert!(history.iter().any(|message| message["content"]
            .as_str()
            .map(|content| content.starts_with(crate::context::SUMMARY_PREFIX))
            .unwrap_or(false)));
        assert!(history
            .iter()
            .any(|message| message["content"] == "nueva pregunta"));
        handle.join().unwrap();
        let requests = bodies.lock().unwrap();
        assert!(
            requests[0].contains("Resumen de contexto compactado"),
            "la petición debe llevar el resumen de compactación"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn modo_plan_bloquea_escritura_y_cambia_instrucciones() {
        let root = temp_workspace("plan");
        let (base_url, bodies, handle) = mock_llm(vec![
            tool_call_response("write", r#"{"path":"x.txt","content":"no"}"#),
            final_response("plan listo"),
            final_response("hecho en code"),
        ]);
        let provider = OpenAiProvider::new(base_url, "sk-prueba", "modelo-test");
        let runtime = ToolRuntime::new(&root);
        let policy = PermissionPolicy::new(vec![], true);
        let mut history = Vec::new();
        let mut events: Vec<AgentEvent> = Vec::new();
        let mut on_event = |event: AgentEvent| events.push(event);
        let mut approve = |_request: &ApprovalRequest| ApprovalDecision::Deny;
        let mut config = TurnConfig::new(&mut on_event, &mut approve);
        config.mode = AgentMode::Plan;
        let outcome = run_turn_with(
            &provider,
            &runtime,
            &policy,
            &mut history,
            "Planea un cambio",
            &mut config,
        )
        .unwrap();
        assert_eq!(outcome.text, "plan listo");
        assert!(!root.join("x.txt").exists(), "Plan no debe escribir");
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::ToolResult { output, .. }
                if output.is_error && output.plain_text().contains("no está permitida")
        )));
        assert!(history[0]["content"]
            .as_str()
            .unwrap()
            .contains("Modo PLAN"));

        let mut events2: Vec<AgentEvent> = Vec::new();
        let mut on_event2 = |event: AgentEvent| events2.push(event);
        let mut approve2 = |_request: &ApprovalRequest| ApprovalDecision::Deny;
        let mut config2 = TurnConfig::new(&mut on_event2, &mut approve2);
        config2.mode = AgentMode::Code;
        let outcome = run_turn_with(
            &provider,
            &runtime,
            &policy,
            &mut history,
            "Sigue",
            &mut config2,
        )
        .unwrap();
        assert_eq!(outcome.text, "hecho en code");
        let system = history[0]["content"].as_str().unwrap();
        assert!(system.contains("Modo CÓDIGO"));
        assert!(!system.contains("Modo PLAN"));
        handle.join().unwrap();
        let requests = bodies.lock().unwrap();
        assert!(requests[0].contains("Modo PLAN"));
        assert!(requests[2].contains("Modo CÓDIGO"));
        assert!(!requests[2].contains("Modo PLAN"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn todo_actualiza_plan_y_persiste_por_sesion() {
        let root = temp_workspace("todo");
        let store_dir = temp_workspace("todo-store");
        let store = Store::open(&crate::Paths::from_home(&store_dir).db_path()).unwrap();
        store
            .create_session("s-todo", "demo", "modelo-test")
            .unwrap();
        let (base_url, _bodies, handle) = mock_llm(vec![
            tool_call_response(
                "todo",
                r#"{"items":[{"content":"leer","status":"completed"},{"content":"editar","status":"in_progress","priority":"high"}]}"#,
            ),
            final_response("hecho"),
        ]);
        let provider = OpenAiProvider::new(base_url, "sk-prueba", "modelo-test");
        let runtime = ToolRuntime::new(&root);
        let policy = PermissionPolicy::default();
        let mut history = Vec::new();
        let mut events: Vec<AgentEvent> = Vec::new();
        let mut on_event = |event: AgentEvent| events.push(event);
        let mut asked = 0;
        let mut approve = |_request: &ApprovalRequest| {
            asked += 1;
            ApprovalDecision::Deny
        };
        let mut config = TurnConfig::new(&mut on_event, &mut approve);
        config.session_id = "s-todo";
        config.store = Some(&store);
        let outcome = run_turn_with(
            &provider,
            &runtime,
            &policy,
            &mut history,
            "Organiza el trabajo",
            &mut config,
        )
        .unwrap();
        assert_eq!(outcome.text, "hecho");
        assert_eq!(asked, 0, "todo no debe pedir aprobación");
        assert_eq!(outcome.todos.len(), 2);
        assert_eq!(outcome.todos[1].status, TodoStatus::InProgress);
        assert!(events.iter().any(
            |event| matches!(event, AgentEvent::TodoUpdated { items, .. } if items.len() == 2)
        ));
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::ToolResult { output, .. }
                if output.plain_text().contains("Plan actualizado: 1/2")
        )));
        let stored = store.load_todos("s-todo").unwrap();
        assert_eq!(stored.len(), 2);
        assert_eq!(stored[0].content, "leer");
        assert_eq!(stored[0].status, TodoStatus::Completed);
        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&store_dir);
    }

    #[test]
    fn memoria_curada_editable_por_el_agente() {
        let root = temp_workspace("memory-tool");
        let store_dir = temp_workspace("memory-store");
        let store = Store::open(&crate::Paths::from_home(&store_dir).db_path()).unwrap();
        let (base_url, _bodies, handle) = mock_llm(vec![
            tool_call_response(
                "memory",
                r#"{"action":"add","scope":"proyecto","text":"Usar Blood para buscar"}"#,
            ),
            final_response("guardado"),
        ]);
        let provider = OpenAiProvider::new(base_url, "sk-prueba", "modelo-test");
        let runtime = ToolRuntime::new(&root);
        let policy = PermissionPolicy::default();
        let mut history = Vec::new();
        let mut events: Vec<AgentEvent> = Vec::new();
        let mut on_event = |event: AgentEvent| events.push(event);
        let mut approve = |_request: &ApprovalRequest| ApprovalDecision::Deny;
        let mut config = TurnConfig::new(&mut on_event, &mut approve);
        config.store = Some(&store);
        let outcome = run_turn_with(
            &provider,
            &runtime,
            &policy,
            &mut history,
            "Recuerda esto",
            &mut config,
        )
        .unwrap();
        assert_eq!(outcome.text, "guardado");
        let memories = store.list_memories(None).unwrap();
        assert_eq!(memories.len(), 1);
        assert_eq!(memories[0].text, "Usar Blood para buscar");
        assert_eq!(memories[0].scope, "proyecto");
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::ToolResult { output, .. }
                if output.plain_text().contains("Recuerdo guardado")
        )));
        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&store_dir);
    }

    #[test]
    fn escritura_registra_checkpoint_para_deshacer() {
        let root = temp_workspace("checkpoint");
        let log = root.join("home").join("checkpoints.json");
        let (base_url, _bodies, handle) = mock_llm(vec![
            tool_call_response("write", r#"{"path":"nuevo.txt","content":"hola\n"}"#),
            final_response("ok"),
        ]);
        let provider = OpenAiProvider::new(base_url, "sk-prueba", "modelo-test");
        let runtime = ToolRuntime::new(&root);
        let policy = PermissionPolicy::new(vec![], true);
        let mut history = Vec::new();
        let mut events: Vec<AgentEvent> = Vec::new();
        let mut on_event = |event: AgentEvent| events.push(event);
        let mut approve = |_request: &ApprovalRequest| ApprovalDecision::Deny;
        let mut config = TurnConfig::new(&mut on_event, &mut approve);
        config.session_id = "s1";
        config.checkpoint_log = Some(&log);
        run_turn_with(
            &provider,
            &runtime,
            &policy,
            &mut history,
            "Crea nuevo.txt",
            &mut config,
        )
        .unwrap();
        assert!(root.join("nuevo.txt").is_file());
        let entries = checkpoint::load(&log);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, "nuevo.txt");
        assert!(!entries[0].existed);
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::ToolResult { output, .. }
                if output.metadata.extra.get("checkpoint").is_some()
        )));
        let undone = checkpoint::revert_last(&root, &log).unwrap().unwrap();
        assert_eq!(undone.path, "nuevo.txt");
        assert!(!root.join("nuevo.txt").exists());
        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn subagente_no_puede_leer_salvaguardas() {
        let root = temp_workspace("subagent-safeguard");
        std::fs::write(root.join(".env"), "SECRETO=123\n").unwrap();
        let (base_url, bodies, handle) = mock_llm(vec![
            tool_call_response("subagent", r#"{"prompt":"lee .env"}"#),
            tool_call_response("read", r#"{"path":".env"}"#),
            final_response("no pude leerlo"),
            final_response("listo"),
        ]);
        let provider = OpenAiProvider::new(base_url, "sk-prueba", "modelo-test");
        let runtime = ToolRuntime::new(&root);
        let policy = PermissionPolicy::new(vec![], true);
        let mut history = Vec::new();
        let mut events: Vec<AgentEvent> = Vec::new();
        let mut on_event = |event: AgentEvent| events.push(event);
        let mut approve = |_request: &ApprovalRequest| ApprovalDecision::AllowOnce;
        let mut config = TurnConfig::new(&mut on_event, &mut approve);
        let outcome = run_turn_with(
            &provider,
            &runtime,
            &policy,
            &mut history,
            "Investiga",
            &mut config,
        )
        .unwrap();
        assert_eq!(outcome.text, "listo");
        handle.join().unwrap();
        let requests = bodies.lock().unwrap();
        assert_eq!(requests.len(), 4);
        assert!(
            requests[2].contains("rechazó"),
            "el subagente debe recibir el rechazo de la salvaguarda"
        );
        assert!(
            !requests[2].contains("SECRETO=123"),
            "el contenido de .env nunca debe llegar al subagente"
        );
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::ToolResult { output, .. }
                if output.plain_text().contains("no pude leerlo")
        )));
        assert!(events
            .iter()
            .any(|event| matches!(event, AgentEvent::SubagentStarted { .. })));
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::SubagentFinished { is_error, .. } if !*is_error
        )));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn orquestacion_moa_paralela_y_sintesis() {
        let root = temp_workspace("moa");
        std::fs::write(root.join("a.txt"), "contenido A").unwrap();
        std::fs::write(root.join("b.txt"), "contenido B").unwrap();
        let (base_url, _bodies, handle) = mock_llm(vec![
            tool_call_response(
                "orchestrate",
                r#"{"objective":"auditar el repo","tasks":["revisa a.txt","revisa b.txt"],"synthesize":true}"#,
            ),
            final_response("hallazgo del subagente A"),
            final_response("hallazgo del subagente B"),
            final_response("SINTESIS FINAL"),
            final_response("listo"),
        ]);
        let provider = OpenAiProvider::new(base_url, "sk-prueba", "modelo-test");
        let runtime = ToolRuntime::new(&root);
        let policy = PermissionPolicy::new(vec![], true);
        let mut history = Vec::new();
        let mut events: Vec<AgentEvent> = Vec::new();
        let mut on_event = |event: AgentEvent| events.push(event);
        let mut approve = |_request: &ApprovalRequest| ApprovalDecision::AllowOnce;
        let mut config = TurnConfig::new(&mut on_event, &mut approve);
        let outcome = run_turn_with(
            &provider,
            &runtime,
            &policy,
            &mut history,
            "Audita el repo",
            &mut config,
        )
        .unwrap();
        assert_eq!(outcome.text, "listo");
        handle.join().unwrap();
        let started = events
            .iter()
            .filter(|event| matches!(event, AgentEvent::SubagentStarted { .. }))
            .count();
        let finished = events
            .iter()
            .filter(|event| matches!(event, AgentEvent::SubagentFinished { is_error, .. } if !*is_error))
            .count();
        assert_eq!(started, 2);
        assert_eq!(finished, 2);
        let result = events
            .iter()
            .find_map(|event| match event {
                AgentEvent::ToolResult { output, .. } if output.metadata.backend == "rust:moa" => {
                    Some(output)
                }
                _ => None,
            })
            .expect("debe haber un ToolResult con síntesis MoA");
        assert!(!result.is_error);
        assert_eq!(result.plain_text(), "SINTESIS FINAL");
        assert_eq!(result.metadata.extra.get("tasks"), Some(&json!(2)));
        assert_eq!(result.metadata.extra.get("synthesis"), Some(&json!(true)));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn razonamiento_se_emite_como_reasoning_delta() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            for _ in 0..1 {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let mut raw = Vec::new();
                let mut buffer = [0u8; 4096];
                loop {
                    let read = stream.read(&mut buffer).unwrap_or(0);
                    if read == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buffer[..read]);
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        let text = String::from_utf8_lossy(&raw[..pos]);
                        let length = text
                            .lines()
                            .find_map(|line| {
                                line.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .and_then(|v| v.trim().parse::<usize>().ok())
                            })
                            .unwrap_or(0);
                        if raw.len() >= pos + 4 + length {
                            break;
                        }
                    }
                }
                let body = json!({
                    "choices": [{"message": {
                        "content": "respuesta final",
                        "reasoning_content": "voy a pensarlo"
                    }}],
                    "usage": {"prompt_tokens": 1, "completion_tokens": 1}
                })
                .to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        let root = temp_workspace("reasoning");
        let provider = OpenAiProvider::new(format!("http://{addr}/v1"), "sk-prueba", "modelo-test");
        let runtime = ToolRuntime::new(&root);
        let policy = PermissionPolicy::new(vec![], true);
        let mut history = Vec::new();
        let mut events: Vec<AgentEvent> = Vec::new();
        let mut on_event = |event: AgentEvent| events.push(event);
        let mut approve = |_request: &ApprovalRequest| ApprovalDecision::AllowOnce;
        let mut config = TurnConfig::new(&mut on_event, &mut approve);
        let outcome = run_turn_with(
            &provider,
            &runtime,
            &policy,
            &mut history,
            "piensa",
            &mut config,
        )
        .unwrap();
        handle.join().unwrap();
        assert_eq!(outcome.text, "respuesta final");
        let reasoning: String = events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::ReasoningDelta { delta, .. } => Some(delta.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(reasoning, "voy a pensarlo");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn alias_edit_file_genera_diff_y_checkpoint() {
        let root = temp_workspace("alias-edit");
        std::fs::write(root.join("base.txt"), "hola mundo\n").unwrap();
        let log = root.join("checkpoints.json");
        let (base_url, _bodies, handle) = mock_llm(vec![
            tool_call_response(
                "edit_file",
                r#"{"path":"base.txt","old":"hola","new":"adios"}"#,
            ),
            final_response("hecho"),
        ]);
        let provider = OpenAiProvider::new(base_url, "sk-prueba", "modelo-test");
        let runtime = ToolRuntime::new(&root);
        let policy = PermissionPolicy::new(vec![], true);
        let mut history = Vec::new();
        let mut events: Vec<AgentEvent> = Vec::new();
        let mut on_event = |event: AgentEvent| events.push(event);
        let mut approve = |_request: &ApprovalRequest| ApprovalDecision::AllowOnce;
        let mut config = TurnConfig::new(&mut on_event, &mut approve);
        config.checkpoint_log = Some(log.as_path());
        let outcome = run_turn_with(
            &provider,
            &runtime,
            &policy,
            &mut history,
            "edita base.txt",
            &mut config,
        )
        .unwrap();
        assert_eq!(outcome.text, "hecho");
        handle.join().unwrap();
        assert!(std::fs::read_to_string(root.join("base.txt"))
            .unwrap()
            .contains("adios mundo"));
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::ToolResult { output, .. }
                if output.metadata.extra.get("diff").is_some()
                    && output.metadata.extra.get("checkpoint").is_some()
        )));
        assert!(log.is_file());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn exec_shell_emite_salida_en_vivo() {
        let root = temp_workspace("shell-live");
        let command = if cfg!(windows) {
            "Write-Output 'hola-vivo'"
        } else {
            "echo hola-vivo"
        };
        let (base_url, _bodies, handle) = mock_llm(vec![
            tool_call_response("exec_shell", &json!({"command": command}).to_string()),
            final_response("terminado"),
        ]);
        let provider = OpenAiProvider::new(base_url, "sk-prueba", "modelo-test");
        let runtime = ToolRuntime::new(&root);
        let policy = PermissionPolicy::new(vec![], true);
        let mut history = Vec::new();
        let mut events: Vec<AgentEvent> = Vec::new();
        let mut on_event = |event: AgentEvent| events.push(event);
        let mut approve = |_request: &ApprovalRequest| ApprovalDecision::AllowOnce;
        let mut config = TurnConfig::new(&mut on_event, &mut approve);
        let outcome = run_turn_with(
            &provider,
            &runtime,
            &policy,
            &mut history,
            "ejecuta shell",
            &mut config,
        )
        .unwrap();
        assert_eq!(outcome.text, "terminado");
        handle.join().unwrap();
        let live: String = events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::ToolOutputDelta { stream, delta, .. } if stream == "stdout" => {
                    Some(delta.as_str())
                }
                _ => None,
            })
            .collect();
        assert!(live.contains("hola-vivo"), "salida en vivo: {live:?}");
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::ToolResult { output, .. }
                if !output.is_error && output.plain_text().contains("hola-vivo")
        )));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn turno_anthropic_ejecuta_tool_use_y_tool_result() {
        let root = temp_workspace("anthropic");
        std::fs::write(root.join("nota.txt"), "contenido anthropic").unwrap();
        let first = sse_body(&[
            "{\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":18,\"output_tokens\":0}}}",
            "{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}",
            "{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"Voy a listar\"}}",
            "{\"type\":\"content_block_stop\",\"index\":0}",
            "{\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"list_dir\",\"input\":{}}}",
            "{\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\\\".\\\"}\"}}",
            "{\"type\":\"content_block_stop\",\"index\":1}",
            "{\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":9}}",
            "{\"type\":\"message_stop\"}",
        ]);
        let second = sse_body(&[
            "{\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":40,\"output_tokens\":0}}}",
            "{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}",
            "{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Listo: \"}}",
            "{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"nota.txt está\"}}",
            "{\"type\":\"content_block_stop\",\"index\":0}",
            "{\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":6}}",
            "{\"type\":\"message_stop\"}",
        ]);
        let (base_url, bodies, handle) = mock_sse(vec![first, second]);
        let provider =
            AnthropicProvider::new(base_url, "sk-ant-prueba", "claude-sonnet-4-20250514");
        let runtime = ToolRuntime::new(&root);
        let policy = PermissionPolicy::new(vec![], true);
        let mut history = Vec::new();
        let mut events: Vec<AgentEvent> = Vec::new();
        let mut on_event = |event: AgentEvent| events.push(event);
        let mut approve = |_request: &ApprovalRequest| ApprovalDecision::AllowOnce;
        let mut config = TurnConfig::new(&mut on_event, &mut approve);
        let outcome = run_turn_with(
            &provider,
            &runtime,
            &policy,
            &mut history,
            "Lista el workspace",
            &mut config,
        )
        .unwrap();
        assert_eq!(outcome.text, "Listo: nota.txt está");
        assert_eq!(outcome.tool_calls, 1);
        assert_eq!(outcome.input_tokens, 58);
        assert_eq!(outcome.output_tokens, 15);
        handle.join().unwrap();
        let requests = bodies.lock().unwrap().clone();
        assert_eq!(requests.len(), 2);
        assert!(requests[0].contains("\"tools\""));
        assert!(requests[0].contains("\"input_schema\""));
        assert!(requests[1].contains("\"tool_result\""));
        assert!(requests[1].contains("\"tool_use_id\":\"toolu_1\""));
        assert!(requests[1].contains("nota.txt"));
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::ReasoningDelta { delta, .. } if delta.contains("Voy a listar")
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::ToolCallRequested { name, .. } if name == "list_dir"
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::ToolResult { output, .. }
                if !output.is_error && output.plain_text().contains("nota.txt")
        )));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn turno_nim_sse_ejecuta_tool_call_sin_cortarse() {
        let root = temp_workspace("nim-sse");
        std::fs::write(root.join("objetivo.txt"), "hola nim").unwrap();
        let first = sse_body(&[
            "{\"choices\":[{\"delta\":{\"reasoning_content\":\"Debo listar el directorio\"}}]}",
            "{\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_nim\",\"function\":{\"name\":\"list_dir\",\"arguments\":\"{\\\"pa\"}}]}}]}",
            "{\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"th\\\":\\\".\\\"}\"}}]}}]}",
            "{\"choices\":[],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":6}}",
        ]);
        let second = sse_body(&[
            "{\"choices\":[{\"delta\":{\"content\":\"Hecho NIM\"}}]}",
            "{\"choices\":[],\"usage\":{\"prompt_tokens\":20,\"completion_tokens\":4}}",
        ]);
        let (base_url, bodies, handle) = mock_sse(vec![first, second]);
        let provider =
            OpenAiProvider::new(base_url, "sk-nim", "nvidia/nemotron-3.5-lightning-30b-a3b");
        let runtime = ToolRuntime::new(&root);
        let policy = PermissionPolicy::new(vec![], true);
        let mut history = Vec::new();
        let mut events: Vec<AgentEvent> = Vec::new();
        let mut on_event = |event: AgentEvent| events.push(event);
        let mut approve = |_request: &ApprovalRequest| ApprovalDecision::AllowOnce;
        let mut config = TurnConfig::new(&mut on_event, &mut approve);
        let outcome = run_turn_with(
            &provider,
            &runtime,
            &policy,
            &mut history,
            "Lista el directorio",
            &mut config,
        )
        .unwrap();
        assert_eq!(outcome.text, "Hecho NIM");
        assert_eq!(outcome.tool_calls, 1);
        assert_eq!(outcome.input_tokens, 32);
        assert_eq!(outcome.output_tokens, 10);
        handle.join().unwrap();
        let requests = bodies.lock().unwrap().clone();
        assert_eq!(requests.len(), 2);
        assert!(requests[0].contains("\"tools\""));
        assert!(requests[1].contains("call_nim"));
        assert!(requests[1].contains("objetivo.txt"));
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::ToolCallRequested { name, .. } if name == "list_dir"
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::ToolResult { output, .. }
                if !output.is_error && output.plain_text().contains("objetivo.txt")
        )));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn turno_nim_recupera_tool_call_de_content_y_lo_ejecuta() {
        let root = temp_workspace("nim-content");
        std::fs::write(root.join("datos.txt"), "contenido nim").unwrap();
        let (base_url, bodies, handle) = mock_llm(vec![
            json!({
                "choices": [{"message": {
                    "content": "<tool_call>{\"name\":\"list_dir\",\"arguments\":{\"path\":\".\"}}</tool_call>",
                    "reasoning_content": "necesito listar"
                }}],
                "usage": {"prompt_tokens": 10, "completion_tokens": 5}
            }),
            final_response("NIM content ok"),
        ]);
        let provider =
            OpenAiProvider::new(base_url, "sk-nim", "nvidia/nemotron-3.5-lightning-30b-a3b");
        let runtime = ToolRuntime::new(&root);
        let policy = PermissionPolicy::new(vec![], true);
        let mut history = Vec::new();
        let mut events: Vec<AgentEvent> = Vec::new();
        let mut on_event = |event: AgentEvent| events.push(event);
        let mut approve = |_request: &ApprovalRequest| ApprovalDecision::AllowOnce;
        let mut config = TurnConfig::new(&mut on_event, &mut approve);
        let outcome = run_turn_with(
            &provider,
            &runtime,
            &policy,
            &mut history,
            "Lista",
            &mut config,
        )
        .unwrap();
        assert_eq!(outcome.text, "NIM content ok");
        assert_eq!(outcome.tool_calls, 1);
        handle.join().unwrap();
        let requests = bodies.lock().unwrap().clone();
        assert_eq!(requests.len(), 2);
        assert!(requests[1].contains("datos.txt"));
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::ToolCallRequested { name, .. } if name == "list_dir"
        )));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn system_prompt_exige_powershell_51_compatible() {
        assert!(SYSTEM_PROMPT.contains("PowerShell 5.1"));
        assert!(SYSTEM_PROMPT.contains("`;`"));
        assert!(SYSTEM_PROMPT.contains("Get-ChildItem"));
        assert!(SYSTEM_PROMPT.contains("`list_dir`") && SYSTEM_PROMPT.contains("`bfd`"));
    }

    #[test]
    fn harness_inyecta_bloque_y_se_adapta_al_cambiar_modelo() {
        let root = temp_workspace("harness-adapt");
        let runtime = ToolRuntime::new(&root);
        let policy = PermissionPolicy::new(vec![], true);
        let mut history = Vec::new();

        let (base_url, _bodies, handle) = mock_llm(vec![final_response("ok claude")]);
        let provider = OpenAiProvider::new(base_url, "sk-prueba", "claude-sonnet-4-20250514");
        let mut events: Vec<AgentEvent> = Vec::new();
        let mut on_event = |event: AgentEvent| events.push(event);
        let mut approve = |_request: &ApprovalRequest| ApprovalDecision::Deny;
        let mut config = TurnConfig::new(&mut on_event, &mut approve);
        let outcome = run_turn_with(
            &provider,
            &runtime,
            &policy,
            &mut history,
            "Hola",
            &mut config,
        )
        .unwrap();
        assert_eq!(outcome.text, "ok claude");
        let system = history[0]["content"].as_str().unwrap();
        assert!(system.contains(harness::HARNESS_START));
        assert!(system.contains("Claude (Anthropic)"));
        handle.join().unwrap();

        let (base_url2, bodies2, handle2) = mock_llm(vec![final_response("ok nim")]);
        let provider2 = OpenAiProvider::new(
            base_url2,
            "sk-prueba",
            "nvidia/nemotron-3.5-lightning-30b-a3b",
        );
        let mut events2: Vec<AgentEvent> = Vec::new();
        let mut on_event2 = |event: AgentEvent| events2.push(event);
        let mut approve2 = |_request: &ApprovalRequest| ApprovalDecision::Deny;
        let mut config2 = TurnConfig::new(&mut on_event2, &mut approve2);
        let outcome2 = run_turn_with(
            &provider2,
            &runtime,
            &policy,
            &mut history,
            "Sigue",
            &mut config2,
        )
        .unwrap();
        assert_eq!(outcome2.text, "ok nim");
        let system2 = history[0]["content"].as_str().unwrap();
        assert_eq!(system2.matches(harness::HARNESS_START).count(), 1);
        assert!(system2.contains("NVIDIA NIM / Nemotron"));
        assert!(!system2.contains("Claude (Anthropic)"));
        handle2.join().unwrap();
        let requests = bodies2.lock().unwrap();
        assert!(requests[0].contains("kitsune-harness"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn contrato_de_evidencia_exige_verificacion_tras_editar() {
        let root = temp_workspace("verify-gate");
        let (base_url, bodies, handle) = mock_llm(vec![
            tool_call_response("write", r#"{"path":"nota.txt","content":"hola"}"#),
            final_response("Listo, escrito"),
            final_response("No hay test ejecutable; verifiqué leyendo el archivo."),
        ]);
        let provider = OpenAiProvider::new(base_url, "sk-prueba", "gpt-4o-mini");
        let runtime = ToolRuntime::new(&root);
        let policy = PermissionPolicy::new(vec![], true);
        let mut history = Vec::new();
        let mut events: Vec<AgentEvent> = Vec::new();
        let mut on_event = |event: AgentEvent| events.push(event);
        let mut approve = |_request: &ApprovalRequest| ApprovalDecision::Deny;
        let mut config = TurnConfig::new(&mut on_event, &mut approve);
        config.verify_gate = true;
        let outcome = run_turn_with(
            &provider,
            &runtime,
            &policy,
            &mut history,
            "Crea nota.txt",
            &mut config,
        )
        .unwrap();
        assert!(outcome.verification_nudged);
        assert_eq!(outcome.evidence.edits, 1);
        assert!(outcome.evidence.requires_verification());
        assert!(outcome.text.contains("No hay test ejecutable"));
        assert!(root.join("nota.txt").exists());
        assert!(history.iter().any(|message| {
            message["role"] == "user"
                && message["content"]
                    .as_str()
                    .map(|content| content.contains("Contrato de Evidencia"))
                    .unwrap_or(false)
        }));
        handle.join().unwrap();
        let requests = bodies.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert!(requests[2].contains("Contrato de Evidencia"));
        assert!(requests[2].contains("Checks POD sugeridos"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn subagente_usa_el_proveedor_configurado_y_lo_reporta() {
        let root = temp_workspace("subagent-model");
        let (main_url, _main_bodies, main_handle) = mock_llm(vec![
            tool_call_response("subagent", r#"{"prompt":"investiga el modulo"}"#),
            final_response("listo con el subagente"),
        ]);
        let (sub_url, sub_bodies, sub_handle) = mock_llm(vec![final_response("hallazgo del sub")]);
        let provider = OpenAiProvider::new(&main_url, "sk-prueba", "modelo-principal");
        let sub_provider: Arc<dyn ToolChatProvider> = Arc::new(OpenAiProvider::new(
            &sub_url,
            "sk-prueba",
            "modelo-subagente",
        ));
        let runtime = ToolRuntime::new(&root);
        let policy = PermissionPolicy::new(vec![], true);
        let mut history = Vec::new();
        let mut events: Vec<AgentEvent> = Vec::new();
        let mut on_event = |event: AgentEvent| events.push(event);
        let mut approve = |_request: &ApprovalRequest| ApprovalDecision::Deny;
        let mut config = TurnConfig::new(&mut on_event, &mut approve);
        config.subagent_provider = Some(sub_provider);
        let outcome = run_turn_with(
            &provider,
            &runtime,
            &policy,
            &mut history,
            "delega",
            &mut config,
        )
        .unwrap();
        assert!(outcome.text.contains("listo con el subagente"));
        let started_model = events.iter().find_map(|event| match event {
            AgentEvent::SubagentStarted { model, .. } => Some(model.clone()),
            _ => None,
        });
        assert_eq!(started_model.as_deref(), Some("modelo-subagente"));
        let sub_requests = sub_bodies.lock().unwrap();
        assert_eq!(sub_requests.len(), 1);
        assert!(sub_requests[0].contains("investiga el modulo"));
        main_handle.join().unwrap();
        sub_handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn turno_con_imagen_envia_parte_image_url_al_modelo() {
        let root = temp_workspace("vision");
        let (base_url, bodies, handle) = mock_llm(vec![final_response("veo la imagen")]);
        let provider = OpenAiProvider::new(&base_url, "sk-prueba", "gpt-4o");
        let runtime = ToolRuntime::new(&root);
        let policy = PermissionPolicy::new(vec![], true);
        let mut history = Vec::new();
        let mut events: Vec<AgentEvent> = Vec::new();
        let mut on_event = |event: AgentEvent| events.push(event);
        let mut approve = |_request: &ApprovalRequest| ApprovalDecision::Deny;
        let mut config = TurnConfig::new(&mut on_event, &mut approve);
        config.user_images.push(ImageInput {
            media_type: "image/png".into(),
            data_base64: crate::llm::base64_encode(b"hola"),
            name: "foto.png".into(),
        });
        let outcome = run_turn_with(
            &provider,
            &runtime,
            &policy,
            &mut history,
            "¿qué ves?",
            &mut config,
        )
        .unwrap();
        assert!(outcome.text.contains("veo la imagen"));
        let requests = bodies.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].contains("\"type\":\"image_url\""));
        assert!(requests[0].contains("data:image/png;base64,aG9sYQ=="));
        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn pod_plan_sin_permiso_y_pod_check_con_aprobacion_cierra_el_ciclo() {
        let root = temp_workspace("pod-cycle");
        let (base_url, bodies, handle) = mock_llm(vec![
            tool_call_response(
                "pod",
                r#"{"action":"plan","objective":"arregla el contador","touched":1}"#,
            ),
            tool_call_response(
                "pod",
                r#"{"action":"check","objective":"arregla el contador","checks":["echo pod-ok"]}"#,
            ),
            final_response("POD cerrado con evidencia"),
        ]);
        let provider = OpenAiProvider::new(base_url, "sk-prueba", "gpt-4o-mini");
        let runtime = ToolRuntime::new(&root);
        // Política por defecto (sin acceso completo): `pod plan` no pide
        // permiso; `pod check` sí, como shell.
        let policy = PermissionPolicy::new(vec![], false);
        let paths = crate::Paths::from_home(root.join("home"));
        std::fs::create_dir_all(&paths.home).unwrap();
        let store = Store::open(&paths.db_path()).unwrap();
        store.create_session("s-pod", "POD", "gpt-4o-mini").unwrap();
        let mut history = Vec::new();
        let mut events: Vec<AgentEvent> = Vec::new();
        let mut on_event = |event: AgentEvent| events.push(event);
        let mut approvals: Vec<String> = Vec::new();
        let mut approve = |request: &ApprovalRequest| {
            approvals.push(request.tool.clone());
            ApprovalDecision::AllowOnce
        };
        let mut config = TurnConfig::new(&mut on_event, &mut approve);
        config.store = Some(&store);
        config.session_id = "s-pod";
        let outcome = run_turn_with(
            &provider,
            &runtime,
            &policy,
            &mut history,
            "Arregla el contador",
            &mut config,
        )
        .unwrap();
        assert_eq!(approvals, vec!["pod".to_string()]);
        assert!(outcome.text.contains("POD cerrado con evidencia"));
        assert_eq!(outcome.evidence.verifications_ok, 1);
        assert_eq!(outcome.evidence.status(), "sin cambios");
        let tool_texts: Vec<String> = history
            .iter()
            .filter(|message| message["role"] == "tool")
            .filter_map(|message| message["content"].as_str().map(str::to_string))
            .collect();
        assert!(tool_texts[0].contains("POD · nivel 1"));
        assert!(tool_texts[0].contains("Definición de terminado"));
        assert!(tool_texts[1].contains("POD OK"));
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::ToolResult { output, .. } if output.metadata.backend == "rust:pod"
        )));
        let runs = store.list_pod_runs(5).unwrap();
        assert_eq!(runs.len(), 1);
        assert!(runs[0].passed);
        assert_eq!(runs[0].session_id, "s-pod");
        handle.join().unwrap();
        let requests = bodies.lock().unwrap();
        assert_eq!(requests.len(), 3);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn pod_check_se_deniega_en_modo_plan() {
        let root = temp_workspace("pod-plan");
        let (base_url, _bodies, handle) = mock_llm(vec![
            tool_call_response("pod", r#"{"action":"check","checks":["echo no"]}"#),
            final_response("no puedo ejecutar checks en Plan"),
        ]);
        let provider = OpenAiProvider::new(base_url, "sk-prueba", "gpt-4o-mini");
        let runtime = ToolRuntime::new(&root);
        let policy = PermissionPolicy::new(vec![], true);
        let mut history = Vec::new();
        let mut events: Vec<AgentEvent> = Vec::new();
        let mut on_event = |event: AgentEvent| events.push(event);
        let mut approve = |_request: &ApprovalRequest| ApprovalDecision::Deny;
        let mut config = TurnConfig::new(&mut on_event, &mut approve);
        config.mode = AgentMode::Plan;
        let outcome = run_turn_with(
            &provider,
            &runtime,
            &policy,
            &mut history,
            "Ejecuta los checks",
            &mut config,
        )
        .unwrap();
        assert_eq!(outcome.evidence.verifications_ok, 0);
        assert!(history.iter().any(|message| {
            message["role"] == "tool"
                && message["content"]
                    .as_str()
                    .map(|content| content.contains("no está permitida en el perfil actual"))
                    .unwrap_or(false)
        }));
        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    struct QueueInjectProvider {
        queue: LiveMessageQueue,
        seen: Mutex<Vec<Vec<Value>>>,
    }

    impl crate::llm::ToolChatProvider for QueueInjectProvider {
        fn name(&self) -> &str {
            "mock-cola"
        }

        fn model(&self) -> &str {
            "mock-cola-model"
        }

        fn chat_with_tools(
            &self,
            messages: &[Value],
            _tools: &[Value],
        ) -> Result<crate::llm::ChatReply, crate::llm::LlmError> {
            let call_number = {
                let mut guard = self.seen.lock().unwrap();
                guard.push(messages.to_vec());
                guard.len()
            };
            if call_number == 1 {
                self.queue
                    .lock()
                    .unwrap()
                    .push_back("añade también el test".to_string());
                Ok(crate::llm::ChatReply {
                    tool_calls: vec![crate::llm::ToolCall {
                        id: "c1".into(),
                        name: "list_dir".into(),
                        arguments: r#"{"path":"."}"#.into(),
                    }],
                    ..Default::default()
                })
            } else {
                Ok(crate::llm::ChatReply {
                    content: "hecho con la indicación".into(),
                    ..Default::default()
                })
            }
        }
    }

    #[test]
    fn inyeccion_en_vivo_anade_mensaje_del_usuario_antes_de_la_siguiente_llamada() {
        let root = temp_workspace("live-inject");
        std::fs::write(root.join("a.txt"), "hola").unwrap();
        let queue: LiveMessageQueue = Arc::new(Mutex::new(VecDeque::new()));
        let provider = QueueInjectProvider {
            queue: queue.clone(),
            seen: Mutex::new(Vec::new()),
        };
        let runtime = ToolRuntime::new(&root);
        let policy = PermissionPolicy::new(vec![], true);
        let mut history = Vec::new();
        let mut events: Vec<AgentEvent> = Vec::new();
        let mut on_event = |event: AgentEvent| events.push(event);
        let mut approve = |_request: &ApprovalRequest| ApprovalDecision::Deny;
        let mut config = TurnConfig::new(&mut on_event, &mut approve);
        config.live_messages = Some(queue.clone());
        let outcome = run_turn_with(
            &provider,
            &runtime,
            &policy,
            &mut history,
            "Lista el directorio",
            &mut config,
        )
        .unwrap();
        assert_eq!(outcome.text, "hecho con la indicación");
        assert_eq!(outcome.injected_messages, 1);
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::UserMessageInjected { text, .. } if text.contains("añade también el test")
        )));
        let requests = provider.seen.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(!requests[0].iter().any(|message| {
            message["role"] == "user"
                && message["content"]
                    .as_str()
                    .unwrap_or("")
                    .contains("añade también")
        }));
        // La segunda petición incluye el tool-result y justo después la indicación en vivo.
        let second = &requests[1];
        let tool_index = second
            .iter()
            .position(|message| message["role"] == "tool")
            .expect("tool result");
        let injected_index = second
            .iter()
            .position(|message| {
                message["role"] == "user"
                    && message["content"]
                        .as_str()
                        .unwrap_or("")
                        .contains("añade también")
            })
            .expect("mensaje inyectado");
        assert!(injected_index > tool_index);
        assert!(history.iter().any(|message| {
            message["role"] == "user"
                && message["content"]
                    .as_str()
                    .unwrap_or("")
                    .contains("añade también")
        }));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn comportamiento_del_agente_se_inyecta_y_se_refresca_en_la_sesion() {
        let root = temp_workspace("behavior");
        let (base_url, bodies, handle) = mock_llm(vec![
            final_response("respuesta concisa"),
            final_response("respuesta exhaustiva"),
        ]);
        let provider = OpenAiProvider::new(base_url, "sk-prueba", "gpt-4o-mini");
        let runtime = ToolRuntime::new(&root);
        let policy = PermissionPolicy::new(vec![], true);
        let mut history = Vec::new();
        let mut on_event = |_event: AgentEvent| {};
        let mut approve = |_request: &ApprovalRequest| ApprovalDecision::Deny;
        {
            let mut config = TurnConfig::new(&mut on_event, &mut approve);
            config.agent_behavior = harness::AgentBehavior::Concise;
            let outcome = run_turn_with(
                &provider,
                &runtime,
                &policy,
                &mut history,
                "Hola",
                &mut config,
            )
            .unwrap();
            assert_eq!(outcome.text, "respuesta concisa");
        }
        {
            let mut config = TurnConfig::new(&mut on_event, &mut approve);
            config.agent_behavior = harness::AgentBehavior::Thorough;
            let outcome = run_turn_with(
                &provider,
                &runtime,
                &policy,
                &mut history,
                "Sigue",
                &mut config,
            )
            .unwrap();
            assert_eq!(outcome.text, "respuesta exhaustiva");
        }
        let system = history[0]["content"].as_str().unwrap();
        assert_eq!(system.matches(harness::HARNESS_START).count(), 1);
        assert!(system.contains("Comportamiento elegido por el usuario (Exhaustivo)"));
        assert!(!system.contains("Comportamiento elegido por el usuario (Conciso)"));
        handle.join().unwrap();
        let requests = bodies.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[0].contains("Comportamiento elegido por el usuario (Conciso)"));
        assert!(requests[1].contains("Comportamiento elegido por el usuario (Exhaustivo)"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn limite_de_pasos_cierra_con_resumen_sin_error() {
        let root = temp_workspace("step-limit");
        let (base_url, bodies, handle) = mock_llm(vec![
            tool_call_response("list_dir", r#"{"path":"."}"#),
            tool_call_response("list_dir", r#"{"path":"."}"#),
            final_response("Resumen tras el límite de pasos"),
        ]);
        let provider = OpenAiProvider::new(base_url, "sk-prueba", "gpt-4o-mini");
        let runtime = ToolRuntime::new(&root);
        let policy = PermissionPolicy::new(vec![], true);
        let mut history = Vec::new();
        let mut events: Vec<AgentEvent> = Vec::new();
        let mut on_event = |event: AgentEvent| events.push(event);
        let mut approve = |_request: &ApprovalRequest| ApprovalDecision::Deny;
        let mut config = TurnConfig::new(&mut on_event, &mut approve);
        config.max_iterations = Some(3);
        let outcome = run_turn_with(
            &provider,
            &runtime,
            &policy,
            &mut history,
            "Lista",
            &mut config,
        )
        .unwrap();
        assert!(outcome.step_limit_reached);
        assert_eq!(outcome.iterations, 3);
        assert_eq!(outcome.text, "Resumen tras el límite de pasos");
        assert!(events
            .iter()
            .any(|event| matches!(event, AgentEvent::StepLimitReached { iterations: 3, .. })));
        handle.join().unwrap();
        let requests = bodies.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert!(requests[2].contains("Límite de pasos alcanzado"));
        assert!(requests[2].contains("\"tools\":[]"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn guarda_detiene_bucle_que_ignora_avisos_y_cierra_con_resumen() {
        let root = temp_workspace("guard-stop");
        std::fs::write(root.join("nota.txt"), "hola\n").unwrap();
        let mut responses = Vec::new();
        for _ in 0..5 {
            responses.push(tool_call_response("read", r#"{"path":"nota.txt"}"#));
        }
        responses.push(final_response("Resumen tras detectar bucle"));
        let (base_url, bodies, handle) = mock_llm(responses);
        let provider = OpenAiProvider::new(base_url, "sk-prueba", "gpt-4o-mini");
        let runtime = ToolRuntime::new(&root);
        let policy = PermissionPolicy::new(vec![], true);
        let mut history = Vec::new();
        let mut events: Vec<AgentEvent> = Vec::new();
        let mut on_event = |event: AgentEvent| events.push(event);
        let mut approve = |_request: &ApprovalRequest| ApprovalDecision::Deny;
        let mut config = TurnConfig::new(&mut on_event, &mut approve);
        config.max_iterations = Some(20);
        let outcome = run_turn_with(
            &provider,
            &runtime,
            &policy,
            &mut history,
            "Lee nota.txt",
            &mut config,
        )
        .unwrap();
        assert!(outcome.step_limit_reached);
        assert_eq!(outcome.text, "Resumen tras detectar bucle");
        assert_eq!(outcome.iterations, 6);
        assert!(outcome.guard_nudges >= 1);
        handle.join().unwrap();
        let requests = bodies.lock().unwrap();
        assert_eq!(requests.len(), 6);
        assert!(requests[5].contains("Límite de pasos alcanzado"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn pod_desactivado_no_ofrece_herramienta_ni_ejecuta_checks() {
        let root = temp_workspace("pod-off");
        let (base_url, bodies, handle) = mock_llm(vec![
            tool_call_response("pod", r#"{"action":"check","checks":["echo no"]}"#),
            final_response("POD está apagado"),
        ]);
        let provider = OpenAiProvider::new(base_url, "sk-prueba", "gpt-4o-mini");
        let runtime = ToolRuntime::new(&root);
        let policy = PermissionPolicy::new(vec![], true);
        let mut history = Vec::new();
        let mut events: Vec<AgentEvent> = Vec::new();
        let mut on_event = |event: AgentEvent| events.push(event);
        let mut approve = |_request: &ApprovalRequest| ApprovalDecision::AllowOnce;
        let mut config = TurnConfig::new(&mut on_event, &mut approve);
        config.pod_enabled = false;
        let outcome = run_turn_with(
            &provider,
            &runtime,
            &policy,
            &mut history,
            "Cierra el POD",
            &mut config,
        )
        .unwrap();
        assert_eq!(outcome.text, "POD está apagado");
        assert_eq!(outcome.evidence.verifications_ok, 0);
        assert_eq!(outcome.evidence.verifications_failed, 0);
        assert!(history.iter().any(|message| {
            message["role"] == "tool"
                && message["content"]
                    .as_str()
                    .map(|content| content.contains("desactivada"))
                    .unwrap_or(false)
        }));
        handle.join().unwrap();
        let requests = bodies.lock().unwrap();
        assert_eq!(requests.len(), 2);
        // Ni protocolo POD en el sistema ni herramienta ofrecida al modelo.
        assert!(!requests[0].contains("Ciclo POD"));
        assert!(!requests[0].contains("POD orientativo"));
        assert!(!requests[0].contains("\"name\":\"pod\""));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn guarda_de_bucle_avisa_tras_repetir_la_misma_llamada() {
        let root = temp_workspace("guard-repeat");
        std::fs::write(root.join("nota.txt"), "hola guarda\n").unwrap();
        let (base_url, bodies, handle) = mock_llm(vec![
            tool_call_response("read", r#"{"path":"nota.txt"}"#),
            tool_call_response("read", r#"{"path":"nota.txt"}"#),
            tool_call_response("read", r#"{"path":"nota.txt"}"#),
            final_response("ya tengo el contenido"),
        ]);
        let provider = OpenAiProvider::new(base_url, "sk-prueba", "gpt-4o-mini");
        let runtime = ToolRuntime::new(&root);
        let policy = PermissionPolicy::new(vec![], true);
        let mut history = Vec::new();
        let mut on_event = |_event: AgentEvent| {};
        let mut approve = |_request: &ApprovalRequest| ApprovalDecision::Deny;
        let mut config = TurnConfig::new(&mut on_event, &mut approve);
        let outcome = run_turn_with(
            &provider,
            &runtime,
            &policy,
            &mut history,
            "Lee nota.txt",
            &mut config,
        )
        .unwrap();
        assert_eq!(outcome.text, "ya tengo el contenido");
        assert_eq!(outcome.guard_nudges, 1);
        assert!(history.iter().any(|message| {
            message["role"] == "user"
                && message["content"]
                    .as_str()
                    .map(|content| content.contains("Guarda de bucle"))
                    .unwrap_or(false)
        }));
        // La corrección se inyecta después del resultado de la 3.ª lectura,
        // antes de la siguiente llamada al modelo.
        handle.join().unwrap();
        let requests = bodies.lock().unwrap();
        assert_eq!(requests.len(), 4);
        assert!(!requests[2].contains("Guarda de bucle"));
        assert!(requests[3].contains("Guarda de bucle"));
        assert!(requests[3].contains("`read`"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn guarda_de_bucle_avisa_tras_errores_consecutivos() {
        let root = temp_workspace("guard-errors");
        let (base_url, bodies, handle) = mock_llm(vec![
            tool_call_response("read", r#"{"path":"no-existe-1.txt"}"#),
            tool_call_response("read", r#"{"path":"no-existe-2.txt"}"#),
            tool_call_response("read", r#"{"path":"no-existe-3.txt"}"#),
            final_response("los archivos no existen"),
        ]);
        let provider = OpenAiProvider::new(base_url, "sk-prueba", "gpt-4o-mini");
        let runtime = ToolRuntime::new(&root);
        let policy = PermissionPolicy::new(vec![], true);
        let mut history = Vec::new();
        let mut on_event = |_event: AgentEvent| {};
        let mut approve = |_request: &ApprovalRequest| ApprovalDecision::Deny;
        let mut config = TurnConfig::new(&mut on_event, &mut approve);
        let outcome = run_turn_with(
            &provider,
            &runtime,
            &policy,
            &mut history,
            "Lee los tres archivos",
            &mut config,
        )
        .unwrap();
        assert_eq!(outcome.text, "los archivos no existen");
        assert_eq!(outcome.guard_nudges, 1);
        assert!(outcome.evidence.errors >= 3);
        handle.join().unwrap();
        let requests = bodies.lock().unwrap();
        assert_eq!(requests.len(), 4);
        assert!(requests[3].contains("3 herramientas seguidas con error"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn definiciones_no_duplican_alias_y_conservan_canonicos() {
        let defs = tool_defs();
        let names: Vec<String> = defs
            .iter()
            .map(|def| {
                def.pointer("/function/name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string()
            })
            .collect();
        for alias in [
            "read_file",
            "write_file",
            "edit_file",
            "grep_search",
            "exec_shell",
        ] {
            assert!(!names.iter().any(|name| name == alias), "alias anunciado: {alias}");
        }
        for canonical in ["read", "write", "edit", "shell"] {
            assert!(names.iter().any(|name| name == canonical));
        }
        // Los alias siguen funcionando al ejecutar aunque no viajen como esquema.
        let read_only = tool_defs_for(ToolProfile::ReadOnly);
        let ro_names: Vec<String> = read_only
            .iter()
            .filter_map(|def| {
                def.pointer("/function/name")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
            })
            .collect();
        assert!(ro_names.contains(&"read".to_string()));
        assert!(!ro_names.contains(&"read_file".to_string()));
        assert!(!ro_names
            .iter()
            .any(|name| matches!(name.as_str(), "write" | "edit" | "shell")));
    }

    #[test]
    fn sistema_cacheable_estable_entre_llamadas_del_mismo_modo() {
        let initial = format!(
            "{}\n\n{}\n\n{}\n\n{}",
            SYSTEM_PROMPT,
            host_environment_prompt(),
            harness::harness_prompt_with_options(
                "openai",
                "gpt-4o-mini",
                true,
                harness::AgentBehavior::Balanced,
            ),
            AgentMode::Code.instructions()
        );
        let mut history = vec![json!({"role": "system", "content": initial.clone()})];
        update_system_mode(
            &mut history,
            AgentMode::Code,
            "openai",
            "gpt-4o-mini",
            true,
            harness::AgentBehavior::Balanced,
        );
        assert_eq!(history[0]["content"], json!(initial));
        update_system_mode(
            &mut history,
            AgentMode::Plan,
            "openai",
            "gpt-4o-mini",
            true,
            harness::AgentBehavior::Balanced,
        );
        let plan = history[0]["content"].as_str().unwrap_or("").to_string();
        assert!(plan.contains("Modo PLAN"));
        assert!(!plan.contains("Modo CÓDIGO"));
        update_system_mode(
            &mut history,
            AgentMode::Plan,
            "openai",
            "gpt-4o-mini",
            true,
            harness::AgentBehavior::Balanced,
        );
        assert_eq!(history[0]["content"], json!(plan));
    }

    #[test]
    fn compacta_diagnosticos_deduplicando_y_conservando_errores() {
        let mut diag = String::new();
        let repetida = format!(
            "src/lib.rs:1: warning: aviso repetido {}",
            "x".repeat(50)
        );
        for _ in 0..20 {
            diag.push_str(&repetida);
            diag.push('\n');
        }
        for index in 0..20 {
            diag.push_str(&format!(
                "src/lib.rs:{index}: warning: aviso único {}\n",
                "y".repeat(60)
            ));
        }
        diag.push_str("error[E0425]: no se encontró `x`\n");
        for index in 20..40 {
            diag.push_str(&format!(
                "src/lib.rs:{index}: warning: aviso único {}\n",
                "z".repeat(60)
            ));
        }
        let compact = compact_diagnostics(&diag);
        assert!(compact.chars().count() < diag.chars().count());
        assert!(compact.contains("E0425"));
        assert_eq!(
            compact.lines().filter(|line| **line == repetida).count(),
            1
        );
        assert!(compact.contains("diagnóstico recortado"));
    }
}
