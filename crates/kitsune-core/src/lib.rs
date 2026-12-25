//! Núcleo de Kitsune.
//!
//! Contiene el motor de turnos, los tipos de evento compartidos con la CLI y
//! la GUI, y los módulos de LLM, herramientas, memoria y permisos. No depende
//! de Slint ni de ninguna interfaz.

pub mod advisor;
pub mod agent;
pub mod checkpoint;
pub mod commands;
pub mod context;
pub mod diagnostics;
pub mod diff;
pub mod evidence;
pub mod external;
pub mod guard;
pub mod handoff;
pub mod harness;
pub mod learning;
pub mod llm;
pub mod lsp;
pub mod mcp;
pub mod memory;
pub mod models_cache;
pub mod modes;
pub mod permissions;
pub mod pod;
pub mod providers;
pub mod sandbox;
pub mod skills;
pub mod tools;

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Nombre visible del producto.
pub const APP_NAME: &str = "Kitsune";

/// Versión del workspace.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Bloque de contenido devuelto por una herramienta.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    Text { text: String },
}

/// Metadatos de una ejecución de herramienta.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ToolMeta {
    pub backend: String,
    pub truncated: bool,
    pub bytes_out: u64,
    pub duration_ms: u64,
    pub extra: serde_json::Value,
}

/// Resultado normalizado de una herramienta.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolOutput {
    pub content: Vec<ContentBlock>,
    pub is_error: bool,
    pub metadata: ToolMeta,
}

impl ToolOutput {
    /// Crea una salida de texto correcta.
    pub fn text(text: impl Into<String>, backend: impl Into<String>) -> Self {
        let text = text.into();
        Self {
            content: vec![ContentBlock::Text { text: text.clone() }],
            is_error: false,
            metadata: ToolMeta {
                backend: backend.into(),
                truncated: false,
                bytes_out: text.len() as u64,
                duration_ms: 0,
                extra: serde_json::Value::Null,
            },
        }
    }

    /// Texto plano concatenado de todos los bloques.
    pub fn plain_text(&self) -> String {
        self.content
            .iter()
            .map(|block| match block {
                ContentBlock::Text { text } => text.as_str(),
            })
            .collect::<Vec<_>>()
            .join("")
    }
}

/// Estado de una tarea del plan del agente (`todo`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    #[default]
    Pending,
    InProgress,
    Completed,
}

impl TodoStatus {
    /// Interpreta el estado enviado por el modelo (inglés o español).
    pub fn parse(raw: &str) -> Self {
        let normalized = raw.trim().to_ascii_lowercase().replace(['-', ' '], "_");
        match normalized.as_str() {
            "in_progress" | "en_progreso" | "encurso" | "haciendo" => Self::InProgress,
            "completed" | "complete" | "done" | "completado" | "hecho" | "terminado" => {
                Self::Completed
            }
            _ => Self::Pending,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InProgress => "in_progress",
            Self::Completed => "completed",
        }
    }

    pub fn label_es(self) -> &'static str {
        match self {
            Self::Pending => "pendiente",
            Self::InProgress => "en curso",
            Self::Completed => "completada",
        }
    }
}

/// Tarea del plan en curso.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoItem {
    pub content: String,
    #[serde(default)]
    pub status: TodoStatus,
    #[serde(default = "default_todo_priority")]
    pub priority: String,
}

fn default_todo_priority() -> String {
    "medium".to_string()
}

impl TodoItem {
    pub fn new(content: impl Into<String>, status: TodoStatus) -> Self {
        Self {
            content: content.into(),
            status,
            priority: "medium".to_string(),
        }
    }
}

/// Resumen breve del plan para eventos y tool-results.
pub fn summarize_todos(items: &[TodoItem]) -> String {
    let total = items.len();
    let done = items
        .iter()
        .filter(|item| item.status == TodoStatus::Completed)
        .count();
    match items
        .iter()
        .find(|item| item.status == TodoStatus::InProgress)
        .map(|item| item.content.as_str())
    {
        Some(active) => format!("{done}/{total} completadas · en curso: {active}"),
        None => format!("{done}/{total} completadas"),
    }
}

/// Eventos que el motor emite hacia la CLI y la GUI.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    TurnStarted {
        session_id: String,
        turn_id: String,
        model: String,
    },
    TextDelta {
        turn_id: String,
        delta: String,
    },
    ReasoningDelta {
        turn_id: String,
        delta: String,
    },
    ToolCallRequested {
        turn_id: String,
        call_id: String,
        name: String,
        arguments: serde_json::Value,
    },
    /// Salida incremental (stdout/stderr) de una herramienta en ejecución
    /// (captura en vivo de `shell`/`exec_shell`).
    ToolOutputDelta {
        turn_id: String,
        call_id: String,
        stream: String,
        delta: String,
    },
    ToolResult {
        turn_id: String,
        call_id: String,
        output: ToolOutput,
    },
    ApprovalRequired {
        turn_id: String,
        call_id: String,
        tool: String,
        origin: String,
        risk: String,
    },
    QuestionAsked {
        turn_id: String,
        question_id: String,
        prompt: String,
    },
    /// Mensaje del usuario inyectado en vivo en un turno en curso.
    UserMessageInjected {
        turn_id: String,
        text: String,
    },
    /// Se agotó el presupuesto de pasos o la guarda detectó estancamiento y el
    /// turno se cerró con una respuesta final sin más herramientas.
    StepLimitReached {
        turn_id: String,
        iterations: usize,
    },
    TodoUpdated {
        turn_id: String,
        items: Vec<TodoItem>,
    },
    SubagentStarted {
        turn_id: String,
        call_id: String,
        prompt: String,
        /// Nombre del rol derivado del objetivo (Explorador, Revisor…).
        role: String,
        /// Modelo asignado al sub-agente en este turno.
        model: String,
    },
    SubagentFinished {
        turn_id: String,
        call_id: String,
        summary: String,
        is_error: bool,
    },
    Usage {
        turn_id: String,
        input_tokens: u64,
        output_tokens: u64,
        /// Tokens de prompt servidos desde la caché del proveedor.
        #[serde(default)]
        cached_tokens: u64,
        cost_usd: f64,
    },
    /// El historial se autocompactó (poda + resumen determinista) antes de una
    /// llamada al modelo para respetar el presupuesto de contexto.
    ContextCompacted {
        turn_id: String,
        removed_messages: usize,
        removed_tool_calls: usize,
        tokens_before: usize,
        tokens_after: usize,
    },
    TurnCompleted {
        turn_id: String,
    },
    Error {
        turn_id: Option<String>,
        message: String,
    },
}

/// Rutas de datos de usuario. Los tests siempre construyen `Paths::from_home`
/// con un directorio temporal y nunca tocan `~/.kitsune` real.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    pub home: PathBuf,
}

impl Paths {
    /// Crea las rutas a partir de un directorio raíz concreto.
    pub fn from_home(root: impl Into<PathBuf>) -> Self {
        Self { home: root.into() }
    }

    /// Resuelve `KITSUNE_HOME` o, si no está definido, el directorio de datos
    /// global del usuario (`%USERPROFILE%\.kitsune` en Windows, `$HOME/.kitsune`
    /// en Unix).
    pub fn from_env() -> Self {
        if let Ok(value) = std::env::var("KITSUNE_HOME") {
            if !value.trim().is_empty() {
                return Self::from_home(value);
            }
        }
        Self::from_home(default_user_data_dir())
    }

    pub fn db_path(&self) -> PathBuf {
        self.home.join("kitsune.db")
    }

    pub fn shims_dir(&self) -> PathBuf {
        self.home.join("shims")
    }

    pub fn audit_path(&self) -> PathBuf {
        self.home.join("permissions-audit.jsonl")
    }

    /// Archivo con los checkpoints de escritura para deshacer cambios.
    pub fn checkpoints_path(&self) -> PathBuf {
        self.home.join("checkpoints.json")
    }

    /// Directorio de comandos personalizados globales (`/nombre`).
    pub fn commands_dir(&self) -> PathBuf {
        self.home.join("commands")
    }

    /// Archivo persistente de proveedores, claves y catálogo de modelos.
    pub fn providers_path(&self) -> PathBuf {
        self.home.join("providers.json")
    }

    /// Caché local del catálogo universal de modelos (`/models` + models.dev).
    pub fn models_cache_path(&self) -> PathBuf {
        self.home.join("models_cache.json")
    }

    /// Crea el directorio raíz si no existe.
    pub fn ensure_dirs(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.home)
    }
}

/// Directorio de datos global por defecto del usuario.
///
/// - Windows: `%USERPROFILE%\.kitsune` (fallback `%HOME%\.kitsune`, luego
///   temporal). Si el destino aún no existe migra `%APPDATA%\Kitsune` y, si
///   falta, `%APPDATA%\KitsuneV2`.
/// - Unix: `$HOME/.kitsune` (fallback `$USERPROFILE`), luego temporal.
///
/// `KITSUNE_HOME` se aplica en [`Paths::from_env`] y nunca dispara migraciones.
pub fn default_user_data_dir() -> PathBuf {
    #[cfg(windows)]
    {
        let profile = non_empty_env("USERPROFILE");
        let home = non_empty_env("HOME");
        let legacy = if profile.is_some() || home.is_some() {
            legacy_data_dirs()
        } else {
            Vec::new()
        };
        return resolve_user_data_dir(
            profile.map(PathBuf::from),
            home.map(PathBuf::from),
            &legacy,
        );
    }
    #[cfg(not(windows))]
    {
        if let Some(home) = non_empty_env("HOME").or_else(|| non_empty_env("USERPROFILE")) {
            return PathBuf::from(home).join(".kitsune");
        }
        std::env::temp_dir().join("kitsune")
    }
}

/// Variable de entorno no vacía (recortada).
fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// Resuelve `%USERPROFILE%\.kitsune` (o `%HOME%\.kitsune`) y migra, solo si el
/// destino aún no existe, los directorios legados en el orden recibido.
#[cfg(windows)]
fn resolve_user_data_dir(
    user_profile: Option<PathBuf>,
    home: Option<PathBuf>,
    legacy_dirs: &[PathBuf],
) -> PathBuf {
    let Some(base) = user_profile.or(home) else {
        return std::env::temp_dir().join("kitsune");
    };
    let target = base.join(".kitsune");
    if !target.exists() {
        for legacy in legacy_dirs {
            if migrate_legacy_data_dir(&target, legacy) {
                break;
            }
        }
    }
    target
}

/// Legados a migrar en orden: `%APPDATA%\Kitsune` y `%APPDATA%\KitsuneV2`.
#[cfg(windows)]
fn legacy_data_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(appdata) = non_empty_env("APPDATA") {
        let base = PathBuf::from(appdata);
        dirs.push(base.join("Kitsune"));
        dirs.push(base.join("KitsuneV2"));
    }
    dirs
}

/// Migra un directorio de datos legado (`%APPDATA%\Kitsune` o
/// `%APPDATA%\KitsuneV2`) al nuevo (`%USERPROFILE%\.kitsune`).
///
/// Solo actúa si el destino no existe y el legado sí. Intenta primero un
/// `rename`; si falla (p. ej. entre volúmenes distintos), copia recursivamente
/// el contenido y conserva el legado como respaldo. Devuelve `true` si migró.
#[cfg(windows)]
fn migrate_legacy_data_dir(new_dir: &std::path::Path, legacy_dir: &std::path::Path) -> bool {
    if new_dir.exists() || !legacy_dir.is_dir() {
        return false;
    }
    if let Some(parent) = new_dir.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if std::fs::rename(legacy_dir, new_dir).is_ok() {
        return true;
    }
    if copy_dir_recursive(legacy_dir, new_dir).is_ok() {
        return true;
    }
    // Copia parcial fallida: se descarta el destino para reintentar después.
    let _ = std::fs::remove_dir_all(new_dir);
    false
}

/// Copia recursiva de archivos y subdirectorios (sin seguir symlinks).
#[cfg(windows)]
fn copy_dir_recursive(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if file_type.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else if file_type.is_file() {
            std::fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

/// Motor mínimo de eco local: responde a cada mensaje troceando el texto para
/// streaming, sin red ni claves.
#[derive(Debug, Clone)]
pub struct Engine {
    session_id: String,
    model: String,
    next_turn: u64,
}

impl Engine {
    pub fn new(session_id: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            model: model.into(),
            next_turn: 0,
        }
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    /// Genera los eventos de un turno de eco troceados para streaming.
    pub fn echo_turn(&mut self, user_text: &str) -> Vec<AgentEvent> {
        self.next_turn += 1;
        let turn_id = format!("turn-{}", self.next_turn);
        let body = format!("eco: {user_text}");
        let mut events = vec![AgentEvent::TurnStarted {
            session_id: self.session_id.clone(),
            turn_id: turn_id.clone(),
            model: self.model.clone(),
        }];
        for delta in llm::split_chunks(&body, 12) {
            events.push(AgentEvent::TextDelta {
                turn_id: turn_id.clone(),
                delta,
            });
        }
        events.push(AgentEvent::TurnCompleted { turn_id });
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_home(tag: &str) -> PathBuf {
        let mut dir = std::env::temp_dir();
        dir.push(format!(
            "kitsune-test-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        dir
    }

    #[test]
    fn paths_respetan_kitsune_home_aislado() {
        let root = temp_home("paths");
        let paths = Paths::from_home(&root);
        assert_eq!(paths.db_path(), root.join("kitsune.db"));
        assert_eq!(paths.shims_dir(), root.join("shims"));
        assert_eq!(paths.audit_path(), root.join("permissions-audit.jsonl"));
        paths.ensure_dirs().unwrap();
        assert!(root.is_dir());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn eventos_serde_ida_y_vuelta() {
        let event = AgentEvent::TextDelta {
            turn_id: "turn-1".into(),
            delta: "hola".into(),
        };
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.contains("\"type\":\"text_delta\""));
        let back: AgentEvent = serde_json::from_str(&json).unwrap();
        assert_eq!(event, back);
    }

    #[test]
    fn motor_eco_trocea_y_completa_turno() {
        let mut engine = Engine::new("sesion-1", "echo");
        let events = engine.echo_turn("hola");
        assert!(matches!(
            events.first(),
            Some(AgentEvent::TurnStarted { .. })
        ));
        assert!(matches!(
            events.last(),
            Some(AgentEvent::TurnCompleted { .. })
        ));
        let texto: String = events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::TextDelta { delta, .. } => Some(delta.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(texto, "eco: hola");
    }

    #[test]
    fn tool_output_texto_plano() {
        let out = ToolOutput::text("resultado", "rust:test");
        assert!(!out.is_error);
        assert_eq!(out.plain_text(), "resultado");
        assert_eq!(out.metadata.backend, "rust:test");
    }

    #[cfg(windows)]
    #[test]
    fn migra_directorio_de_datos_legado() {
        let root = temp_home("migrate");
        let legacy = root.join("KitsuneV2");
        let target = root.join("Kitsune");
        std::fs::create_dir_all(legacy.join("sesiones")).unwrap();
        std::fs::write(legacy.join("providers.json"), "{}").unwrap();
        std::fs::write(legacy.join("sesiones").join("demo.json"), "hola").unwrap();

        assert!(migrate_legacy_data_dir(&target, &legacy));
        assert_eq!(
            std::fs::read_to_string(target.join("providers.json")).unwrap(),
            "{}"
        );
        assert_eq!(
            std::fs::read_to_string(target.join("sesiones").join("demo.json")).unwrap(),
            "hola"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn no_migra_datos_si_el_destino_existe() {
        let root = temp_home("migrate-existing");
        let legacy = root.join("KitsuneV2");
        let target = root.join("Kitsune");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("viejo.json"), "viejo").unwrap();
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("nuevo.json"), "nuevo").unwrap();

        assert!(!migrate_legacy_data_dir(&target, &legacy));
        assert!(target.join("nuevo.json").is_file());
        assert!(!target.join("viejo.json").exists());
        // El legado se conserva intacto cuando el destino ya existe.
        assert!(legacy.join("viejo.json").is_file());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn resuelve_dot_kitsune_en_userprofile_y_migra_appdata_legado() {
        let root = temp_home("default-dot-kitsune");
        let home = root.join("home");
        let legacy_old = root.join("appdata").join("KitsuneV2");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&legacy_old).unwrap();
        std::fs::write(legacy_old.join("providers.json"), "legado").unwrap();

        let target = resolve_user_data_dir(
            Some(home.clone()),
            None,
            std::slice::from_ref(&legacy_old),
        );
        assert_eq!(target, home.join(".kitsune"));
        assert_eq!(
            std::fs::read_to_string(target.join("providers.json")).unwrap(),
            "legado"
        );
        assert!(!legacy_old.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn prioriza_appdata_kitsune_sobre_kitsunev2_al_migrar() {
        let root = temp_home("default-migrate-order");
        let home = root.join("home");
        let legacy_current = root.join("appdata").join("Kitsune");
        let legacy_old = root.join("appdata").join("KitsuneV2");
        std::fs::create_dir_all(&legacy_current).unwrap();
        std::fs::create_dir_all(&legacy_old).unwrap();
        std::fs::write(legacy_current.join("providers.json"), "actual").unwrap();
        std::fs::write(legacy_old.join("providers.json"), "antiguo").unwrap();

        let legacy = vec![legacy_current.clone(), legacy_old.clone()];
        let target = resolve_user_data_dir(Some(home.clone()), None, &legacy);
        assert_eq!(target, home.join(".kitsune"));
        assert_eq!(
            std::fs::read_to_string(target.join("providers.json")).unwrap(),
            "actual"
        );
        assert!(!legacy_current.exists());
        assert!(legacy_old.join("providers.json").is_file());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn fallback_home_y_temporal_sin_userprofile() {
        let root = temp_home("default-home-fallback");
        let home = root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let target = resolve_user_data_dir(None, Some(home.clone()), &[]);
        assert_eq!(target, home.join(".kitsune"));

        let fallback = resolve_user_data_dir(None, None, &[]);
        assert_eq!(fallback, std::env::temp_dir().join("kitsune"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn destino_existente_no_migra_datos_legados() {
        let root = temp_home("default-existing");
        let home = root.join("home");
        let target = home.join(".kitsune");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("providers.json"), "nuevo").unwrap();
        let legacy = root.join("appdata").join("Kitsune");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("providers.json"), "viejo").unwrap();

        let resolved = resolve_user_data_dir(
            Some(home.clone()),
            None,
            std::slice::from_ref(&legacy),
        );
        assert_eq!(resolved, target);
        assert_eq!(
            std::fs::read_to_string(resolved.join("providers.json")).unwrap(),
            "nuevo"
        );
        assert!(legacy.join("providers.json").is_file());
        let _ = std::fs::remove_dir_all(&root);
    }
}
