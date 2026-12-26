//! Estado de proyección de la UI. Los eventos del motor se aplican aquí; la vista
//! GPUI solo lee este estado y llama a `cx.notify()`.

use std::path::{Component, Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::agent::events::{
    AgentEvent, AgentMode, ApprovalRequest, AutonomyMode, ContextBreakdown, ContextStep, DiffInfo,
    ProviderCredential, QuestionRequest, StopReason, ToolStatus, UsageTelemetry,
    default_provider_credentials,
};
use crate::agent::models::{ModelSpec, provider_is_active_with_disabled};
use crate::agent::roles::{AgentBehavior, SubagentProfile};

/// Estado de la consulta de modelos disponibles de un proveedor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProviderDiscoveryStatus {
    Loading,
    Ready(usize),
    Error(String),
}

/// Secciones de la vista dedicada de Ajustes (Ctrl+,).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsSection {
    Preferences,
    Behavior,
    Appearance,
    Providers,
    Models,
    Roles,
    Extensions,
    /// Memoria y aprendizaje: recuerdos persistentes, propuestas de skills/recuerdos.
    Memory,
    Shortcuts,
}

impl SettingsSection {
    pub const ALL: [SettingsSection; 9] = [
        SettingsSection::Preferences,
        SettingsSection::Behavior,
        SettingsSection::Appearance,
        SettingsSection::Providers,
        SettingsSection::Models,
        SettingsSection::Roles,
        SettingsSection::Extensions,
        SettingsSection::Memory,
        SettingsSection::Shortcuts,
    ];

    pub fn label(self) -> &'static str {
        match self {
            SettingsSection::Preferences => "Preferencias",
            SettingsSection::Behavior => "Comportamiento",
            SettingsSection::Appearance => "Apariencia",
            SettingsSection::Providers => "Proveedores",
            SettingsSection::Models => "Modelos",
            SettingsSection::Roles => "Roles (Sub-agentes)",
            SettingsSection::Extensions => "Extensiones & Skills",
            SettingsSection::Memory => "Memoria y aprendizaje",
            SettingsSection::Shortcuts => "Atajos",
        }
    }

    pub fn keywords(self) -> &'static str {
        match self {
            SettingsSection::Preferences => {
                "preferencias workspace modo plan build autonomia ask auto approve pasos coste compactacion"
            }
            SettingsSection::Behavior => {
                "comportamiento agente proactivo directo conciso exhaustivo equilibrado autonomo estilo personalidad"
            }
            SettingsSection::Appearance => {
                "apariencia barra lateral sidebar inspector tema glass mica vidrio oscuro"
            }
            SettingsSection::Providers => {
                "proveedores api key credenciales nvidia nim openai anthropic openrouter endpoint base url conectar"
            }
            SettingsSection::Models => "modelos catalogo contexto precio ventana modelo",
            SettingsSection::Roles => {
                "roles sub-agentes subagentes spawn_subagent explorador modelo rapido"
            }
            SettingsSection::Extensions => {
                "extensiones skills agentes agents.md skill.md herramientas tools blood habilitar mcp plugins servidores externos"
            }
            SettingsSection::Memory => {
                "memoria memory recuerdos persistente aprendizaje hermes propuestas skills experiencia"
            }
            SettingsSection::Shortcuts => "atajos teclado shortcuts ctrl tab enter escape",
        }
    }

    pub fn matches(self, query: &str) -> bool {
        let q = query.trim().to_ascii_lowercase();
        if q.is_empty() {
            return true;
        }
        let hay = format!("{} {}", self.label().to_ascii_lowercase(), self.keywords());
        q.split_whitespace().all(|term| hay.contains(term))
    }
}

/// Pestaña de sesión: snapshot completo del estado visible de una conversación.
#[derive(Clone, Debug)]
pub struct SessionTab {
    pub title: String,
    /// Modelo propio de la pestaña (vacío = usar el modelo global).
    pub model_id: String,
    pub messages: Vec<UiMessage>,
    pub telemetry: UsageTelemetry,
    /// Desglose de contexto de la pestaña (panel Contexto / Timeline).
    pub context_breakdown: ContextBreakdown,
    /// Serie temporal de uso de contexto por paso.
    pub context_steps: Vec<ContextStep>,
    pub turns: u32,
    pub last_iterations: u32,
    pub last_stop: Option<StopReason>,
    pub last_error: Option<String>,
    pub checkpoints: Vec<Checkpoint>,
    pub inspector_tabs: Vec<InspectorTab>,
    pub inspector_active: usize,
}

impl SessionTab {
    pub fn empty(id: u64, context_window: u64) -> Self {
        Self {
            title: format!("Sesión {id}"),
            model_id: String::new(),
            messages: Vec::new(),
            telemetry: UsageTelemetry {
                context_window,
                ..UsageTelemetry::default()
            },
            context_breakdown: ContextBreakdown {
                window_tokens: context_window,
                ..ContextBreakdown::default()
            },
            context_steps: Vec::new(),
            turns: 0,
            last_iterations: 0,
            last_stop: None,
            last_error: None,
            checkpoints: Vec::new(),
            inspector_tabs: Vec::new(),
            inspector_active: 0,
        }
    }
}

/// Snapshot previo de un archivo modificado en un turno (Rewind estilo Claude Code).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Checkpoint {
    #[serde(default)]
    pub turn_id: u64,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub existed: bool,
    #[serde(default)]
    pub before: String,
}

/// Pestaña del Inspector derecho (archivo y/o diff enriquecido).
#[derive(Clone, Debug)]
pub struct InspectorTab {
    pub path: String,
    pub content: Option<String>,
    pub diff: Option<DiffInfo>,
    pub show_diff: bool,
    pub split: bool,
    pub truncated: bool,
}

impl InspectorTab {
    pub fn title(&self) -> String {
        self.path
            .rsplit('/')
            .next()
            .unwrap_or(&self.path)
            .to_string()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CardStatus {
    Running,
    Ok,
    Error,
    Denied,
    #[default]
    Cancelled,
}

impl CardStatus {
    pub fn label(self) -> &'static str {
        match self {
            CardStatus::Running => "ejecutando…",
            CardStatus::Ok => "ok",
            CardStatus::Error => "error",
            CardStatus::Denied => "denegado",
            CardStatus::Cancelled => "cancelado",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolCardView {
    #[serde(default)]
    pub call_id: String,
    #[serde(default)]
    pub tool: String,
    #[serde(default)]
    pub cmd_preview: String,
    #[serde(default)]
    pub status: CardStatus,
    #[serde(default)]
    pub duration_us: u64,
    #[serde(default)]
    pub raw_bytes: usize,
    #[serde(default)]
    pub compressed_bytes: usize,
    #[serde(default)]
    pub tokens_before: usize,
    #[serde(default)]
    pub tokens_after: usize,
    #[serde(default)]
    pub saved_tokens: usize,
    #[serde(default)]
    pub output: String,
    /// Salida en vivo (transitoria): nunca se persiste.
    #[serde(skip, default)]
    pub live_output: String,
    /// Salida de error en vivo (transitoria): nunca se persiste.
    #[serde(skip, default)]
    pub live_stderr: String,
    #[serde(default)]
    pub artifact: Option<String>,
    #[serde(default)]
    pub diff: Option<DiffInfo>,
    #[serde(default)]
    pub file_path: Option<String>,
    #[serde(default)]
    pub expanded: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UiMessage {
    User {
        #[serde(default)]
        text: String,
    },
    Assistant {
        #[serde(default)]
        id: u64,
        #[serde(default)]
        turn_id: u64,
        #[serde(default)]
        iteration: u32,
        #[serde(default)]
        reasoning: String,
        #[serde(default)]
        reasoning_open: bool,
        #[serde(default)]
        reasoning_active: bool,
        #[serde(default)]
        think_secs: f32,
        /// Cronómetro de razonamiento (transitorio): nunca se persiste.
        #[serde(skip, default)]
        think_started: Option<Instant>,
        #[serde(default)]
        text: String,
        #[serde(default)]
        tools: Vec<ToolCardView>,
        #[serde(default)]
        streaming: bool,
        #[serde(default)]
        verified: Option<bool>,
        #[serde(default)]
        stop_label: Option<String>,
        #[serde(default)]
        error: Option<String>,
    },
    Compaction {
        #[serde(default)]
        id: u64,
        #[serde(default)]
        before: usize,
        #[serde(default)]
        after: usize,
        #[serde(default)]
        summary: String,
        #[serde(default)]
        expanded: bool,
    },
    Notice {
        #[serde(default)]
        text: String,
        #[serde(default)]
        is_error: bool,
    },
}

impl UiMessage {
    pub fn is_conversation(&self) -> bool {
        matches!(self, UiMessage::User { .. } | UiMessage::Assistant { .. })
    }
}

/// Esfuerzo de razonamiento por defecto (`auto` = dejar decidir al proveedor).
pub const DEFAULT_REASONING_EFFORT: &str = "auto";

/// Normaliza el esfuerzo de razonamiento: minúsculas y sin espacios; los
/// valores desconocidos o vacíos vuelven a `auto`.
pub fn normalize_reasoning_effort(effort: &str) -> String {
    let normalized = effort.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "auto" | "on" | "off" | "low" | "medium" | "high" | "max" | "minimal" | "xhigh"
        | "none" => normalized,
        _ => DEFAULT_REASONING_EFFORT.to_string(),
    }
}

/// Etiqueta legible de un esfuerzo de razonamiento ya normalizado.
pub fn reasoning_effort_label(effort: &str) -> String {
    match normalize_reasoning_effort(effort).as_str() {
        "auto" => "Auto".to_string(),
        "on" => "On".to_string(),
        "off" => "Off".to_string(),
        "none" => "None".to_string(),
        "xhigh" => "XHigh".to_string(),
        other => {
            let mut chars = other.chars();
            match chars.next() {
                Some(first) => {
                    let mut out: String = first.to_uppercase().collect();
                    out.push_str(chars.as_str());
                    out
                }
                None => "Auto".to_string(),
            }
        }
    }
}

/// Adapta el esfuerzo de razonamiento al vocabulario que soporta el modelo:
/// con interruptor (Kitsune Power o sin niveles publicados) cualquier nivel o
/// `auto` equivale a On y `none` a Off; con niveles publicados solo se elige
/// uno de esos niveles (los no soportados caen a un alias o al nivel por
/// defecto del modelo).
pub fn reasoning_effort_for_model(model: &ModelSpec, effort: &str) -> String {
    model.resolve_reasoning_effort(effort)
}

/// Longitud (en bytes) del sufijo de `text` que podría ser el prefijo de `tag`.
fn partial_tag_suffix_len(text: &str, tag: &str) -> usize {
    let haystack = text.as_bytes();
    let needle = tag.as_bytes();
    let max = needle.len().saturating_sub(1).min(haystack.len());
    for len in (1..=max).rev() {
        if haystack[haystack.len() - len..] == needle[..len] {
            return len;
        }
    }
    0
}

/// Normaliza una ruta de workspace para compararla con `trusted_workspaces`:
/// canónica si existe, sin prefijo verbatim `\\?\`, sin separador final y en
/// minúsculas en Windows.
pub(crate) fn normalize_trusted_path(path: &Path) -> String {
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let cleaned = crate::clean_windows_path(canonical);
    let mut text = cleaned
        .to_string_lossy()
        .replace('/', std::path::MAIN_SEPARATOR_STR);
    let sep = std::path::MAIN_SEPARATOR;
    while text.ends_with(sep) {
        let len = text.len();
        // Conserva la raíz (`/` en Unix, `C:\` en Windows).
        if len <= 1 || (cfg!(windows) && len <= 3) {
            break;
        }
        text.pop();
    }
    if cfg!(windows) {
        text.make_ascii_lowercase();
    }
    text
}

/// Colapsa espacios en blanco para comparar respuestas consecutivas del
/// asistente (p. ej. reintentos de verificación que repiten el mismo texto).
fn normalized_history_text(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Limpia una ruta introducida por la UI: recorta espacios, unifica separadores
/// a `/`, quita el prefijo verbatim de unidad de Windows (`\\?\C:`) y el `./`
/// inicial.
fn clean_workspace_query(raw: &str) -> String {
    let replaced = raw.trim().replace('\\', "/");
    let text = replaced.as_str();
    let text = match text.strip_prefix("//?/") {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => rest,
        _ => text,
    };
    text.trim_start_matches("./").to_string()
}

pub struct AppState {
    pub messages: Vec<UiMessage>,
    pub telemetry: UsageTelemetry,
    /// Desglose de contexto del paso actual (panel Contexto / Timeline).
    pub context_breakdown: ContextBreakdown,
    /// Serie temporal de uso de contexto por paso (máx. 60 puntos).
    pub context_steps: Vec<ContextStep>,
    /// ¿Está abierto el panel de Contexto (lateral/inspector)?
    pub context_panel_open: bool,
    /// Filtro de búsqueda de pestañas de sesión.
    pub session_query: String,
    /// Comandos personalizados cargados de `.kitsune/commands` y ámbito global.
    pub custom_commands: Vec<crate::custom_commands::CustomCommand>,
    pub busy: bool,
    pub mode: AutonomyMode,
    pub model_id: String,
    /// Esfuerzo de razonamiento solicitado (`auto`, `off`, `low`, …).
    pub reasoning_effort: String,
    /// Modelo guardado en preferencias que aún no está en el catálogo (p. ej.
    /// su proveedor se descubre más tarde). Se selecciona al aparecer visible.
    pub preferred_model: Option<String>,
    pub models: Vec<ModelSpec>,
    /// Modelos ocultados por el usuario en el selector (persistentes en
    /// `preferences.json`). No se envían al motor ni aparecen en Composer/Roles.
    pub disabled_models: Vec<String>,
    /// Toggle efímero (no persistido) de Ajustes → Modelos: por defecto los
    /// modelos ocultos no se listan; activarlo los muestra atenuados para
    /// poder volver a mostrarlos.
    pub show_hidden_models: bool,
    /// Estado de los servidores MCP (lo publica el motor con `AgentEvent::McpStatus`).
    pub mcp_servers: Vec<crate::agent::mcp::McpServerStatus>,
    /// Servidores MCP deshabilitados desde Ajustes → Extensiones (persistentes).
    pub disabled_mcp_servers: Vec<String>,
    /// Plugins declarativos deshabilitados desde Ajustes → Extensiones (persistentes).
    pub disabled_plugins: Vec<String>,
    /// Estado del descubrimiento de modelos por `env` de proveedor.
    pub discovery: std::collections::HashMap<String, ProviderDiscoveryStatus>,
    /// Perfil automático del modelo de `spawn_subagent`.
    pub subagent_profile: SubagentProfile,
    /// Estilo de trabajo del agente (se inyecta en el system prompt).
    pub agent_behavior: AgentBehavior,
    pub workspace: PathBuf,
    /// Workspaces aprobados explícitamente por el usuario (rutas normalizadas).
    pub trusted_workspaces: Vec<String>,
    /// ¿El workspace actual está aprobado por el usuario?
    pub workspace_trusted: bool,
    pub pending_approval: Option<ApprovalRequest>,
    /// Pregunta pendiente del agente al usuario (herramienta `question`).
    pub pending_question: Option<QuestionRequest>,
    /// Propuestas de aprendizaje (skills/recuerdos) pendientes de aprobación
    /// en Ajustes → Memoria y aprendizaje (estado global de sesión).
    pub pending_proposals: usize,
    pub sidebar_collapsed: bool,
    pub model_menu_open: bool,
    /// ¿Está abierto el menú rápido de razonamiento del composer?
    pub reasoning_menu_open: bool,
    /// Filtro del popover de modelo del composer.
    pub model_query: String,
    /// Adjuntos multimedia pendientes de envío en el composer (efímeros).
    pub pending_attachments: Vec<crate::agent::context::Attachment>,
    pub next_id: u64,
    pub turns: u32,
    pub last_iterations: u32,
    pub last_stop: Option<StopReason>,
    pub last_error: Option<String>,
    pub blood_summary: String,
    pub agent_mode: AgentMode,
    pub checkpoints: Vec<Checkpoint>,
    pub inspector_open: bool,
    pub inspector_tabs: Vec<InspectorTab>,
    pub inspector_active: usize,
    /// Búsqueda rápida de archivos del Inspector (`Ctrl+P` con Inspector abierto).
    pub inspector_quick_open: bool,
    pub inspector_quick_query: String,
    pub inspector_quick_results: Vec<String>,
    pub inspector_quick_index: usize,
    pub inspector_quick_loading: bool,
    pub rule_files: Vec<String>,
    pub rules_expanded: bool,
    pub mention_open: bool,
    pub mention_query: String,
    pub mention_start: Option<usize>,
    pub mention_suggestions: Vec<String>,
    pub mention_index: usize,
    pub mention_loading: bool,
    pub workspace_editor_open: bool,
    pub settings_open: bool,
    /// Sección activa de la vista de Ajustes.
    pub settings_section: SettingsSection,
    /// ¿El asistente de configuración inicial ya se completó u omitió? Se persiste en preferencias.
    pub onboarding_completed: bool,
    /// Mantener la app minimizada en la barra de tareas al pulsar ✕.
    pub keep_in_background: bool,
    /// ¿Está abierto el asistente de configuración inicial?
    pub onboarding_open: bool,
    /// Paso activo del asistente de configuración (0..=3).
    pub onboarding_step: u8,
    // --- Prueba de salud de modelos (efímera: no se persiste en preferencias) ---
    /// ¿Hay una prueba de salud de modelos en curso?
    pub model_probe_running: bool,
    /// Total de modelos visibles que se están probando.
    pub model_probe_total: u32,
    /// Modelos que ya terminaron la prueba (éxito o error).
    pub model_probe_done: u32,
    /// Modelos que respondieron correctamente.
    pub model_probe_ok: u32,
    /// Modelos ocultados automáticamente tras fallar la última prueba.
    pub model_probe_hidden: u32,
    /// Primer error de la última prueba (recortado) para mostrarlo en la UI.
    pub model_probe_error: Option<String>,
    /// Ids de modelos que respondieron correctamente en la última prueba.
    pub model_probe_working: Vec<String>,
    /// ¿La guía ya lanzó la prueba automática al entrar en el paso de proveedor?
    pub onboarding_probe_started: bool,
    /// ¿El usuario eligió un modelo explícitamente? Si es `false`, la guía
    /// selecciona automáticamente el mejor modelo que funcione.
    pub onboarding_user_picked_model: bool,
    /// Confirmación pendiente para compactar el contexto (acción destructiva).
    pub compact_confirm_open: bool,
    /// Filtro de búsqueda de Ajustes.
    pub settings_search: String,
    /// Filtro de búsqueda de Ajustes → Modelos.
    pub models_search: String,
    /// Índice del proveedor en edición dentro de Ajustes → Proveedores.
    pub provider_editing: usize,
    /// Credenciales por proveedor configuradas en la sesión.
    pub provider_keys: Vec<ProviderCredential>,
    /// Proveedores desactivados por el usuario (env o etiqueta, persistente en
    /// `preferences.json`). Un proveedor desactivado no se considera activo
    /// aunque tenga key de sesión o variable de entorno.
    pub disabled_providers: Vec<String>,
    /// ¿El modo de autonomía se fijó por CLI/entorno (`--auto-approve` /
    /// `KITSUNE_MODE`)? Si es así, no debe sobrescribir la preferencia guardada
    /// salvo que el usuario cambie el modo en la UI.
    pub mode_from_cli: bool,
    /// Último modo de autonomía persistido en preferencias (para no perderlo
    /// cuando la sesión arranca con un modo forzado por CLI/entorno).
    pub persisted_mode: Option<AutonomyMode>,
    /// Modelo asignado al rol `spawn_subagent` (None = auto).
    pub subagent_model: Option<String>,
    /// Extensiones activas: reglas AGENTS.md y skills SKILL.md.
    pub use_agents_md: bool,
    pub use_skill_md: bool,
    /// Herramientas Blood deshabilitadas desde Ajustes → Extensiones.
    pub disabled_tools: Vec<String>,
    // --- Navegación estilo OpenCode Desktop ---
    /// Menú flotante `≡` de la barra superior.
    pub menu_open: bool,
    /// Paleta de comandos `Ctrl+P`.
    pub palette_open: bool,
    pub palette_query: String,
    pub palette_index: usize,
    /// Autocompletado `/` del composer.
    pub slash_open: bool,
    pub slash_query: String,
    pub slash_index: usize,
    /// Pestañas de sesión y pestaña activa.
    pub tabs: Vec<SessionTab>,
    pub active_tab: usize,
    pub next_tab_id: u64,
    /// Rama Git del workspace (detectada fuera del hilo gráfico).
    pub git_branch: Option<String>,
    pub api_key_override: String,
    pub base_url_override: String,
    pub max_steps: u32,
    pub max_turn_cost: f64,
    pub compact_pct: f32,
    /// Familia tipográfica de la UI (vacío = fuente del sistema).
    pub font_family: String,
    /// Envío anónimo de mejoras del Data Flywheel (Ajustes → Preferencias; persistente).
    pub flywheel_opt_in: bool,
    /// Mostrar el bloque de razonamiento en el chat (Ajustes → Apariencia).
    pub show_reasoning: bool,
    /// Último progreso del motor local gratuito (descarga/carga del GGUF; efímero).
    pub local_model_progress: Option<LocalModelProgressView>,
    think_tag_open: bool,
    /// Cola de texto pendiente para detectar etiquetas de pensamiento partidas
    /// entre deltas de streaming.
    think_pending: String,
}

/// Estado visible del motor local gratuito (fase + progreso de descarga/carga).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalModelProgressView {
    pub phase: crate::agent::events::LocalModelPhase,
    pub bytes: u64,
    pub total: u64,
    pub message: Option<String>,
    /// Estimación de tiempo restante de descarga (calculada en la UI con la velocidad reciente).
    pub eta_secs: Option<u64>,
    /// Muestra anterior `(instante, bytes)` usada para estimar la velocidad de descarga.
    pub sample: Option<(std::time::Instant, u64)>,
}

impl AppState {
    pub fn new(
        workspace: PathBuf,
        models: Vec<ModelSpec>,
        model_idx: usize,
        mode: AutonomyMode,
        blood_summary: String,
    ) -> Self {
        // Sin catálogo inicial (producción: los modelos llegan del
        // descubrimiento) no se inventa un modelo estático de reserva: la
        // selección queda vacía hasta que haya modelos disponibles visibles.
        let (model_id, context_window) = match models
            .get(model_idx)
            .cloned()
            .or_else(|| models.first().cloned())
        {
            Some(model) => (model.id, model.context_window),
            None => (String::new(), 0),
        };
        let telemetry = UsageTelemetry {
            context_window,
            ..UsageTelemetry::default()
        };
        let context_breakdown = ContextBreakdown {
            window_tokens: context_window,
            ..ContextBreakdown::default()
        };
        // Límites iniciales: variables de entorno si están definidas (con clamp);
        // si no, valores por defecto (24 pasos y 1.50 USD por turno).
        let max_steps = std::env::var("KITSUNE_MAX_STEPS")
            .ok()
            .and_then(|value| value.trim().parse::<u32>().ok())
            .map(|value| value.clamp(2, 64))
            .unwrap_or(24);
        let max_turn_cost = std::env::var("KITSUNE_MAX_TURN_COST")
            .ok()
            .and_then(|value| value.trim().parse::<f64>().ok())
            .filter(|value| value.is_finite() && *value > 0.0)
            .map(|value| value.clamp(0.01, 500.0))
            .unwrap_or(1.50);
        Self {
            messages: Vec::new(),
            telemetry,
            context_breakdown,
            context_steps: Vec::new(),
            context_panel_open: false,
            session_query: String::new(),
            custom_commands: Vec::new(),
            busy: false,
            mode,
            model_id,
            reasoning_effort: DEFAULT_REASONING_EFFORT.to_string(),
            preferred_model: None,
            models,
            disabled_models: Vec::new(),
            show_hidden_models: false,
            mcp_servers: Vec::new(),
            disabled_mcp_servers: Vec::new(),
            disabled_plugins: Vec::new(),
            discovery: std::collections::HashMap::new(),
            subagent_profile: SubagentProfile::Fast,
            agent_behavior: AgentBehavior::Balanced,
            workspace,
            trusted_workspaces: Vec::new(),
            workspace_trusted: false,
            pending_approval: None,
            pending_question: None,
            pending_proposals: 0,
            // La barra lateral ya no es fija: se activa opcionalmente desde Ajustes (Ctrl+B).
            sidebar_collapsed: true,
            model_menu_open: false,
            reasoning_menu_open: false,
            model_query: String::new(),
            pending_attachments: Vec::new(),
            next_id: 1,
            turns: 0,
            last_iterations: 0,
            last_stop: None,
            last_error: None,
            blood_summary,
            agent_mode: AgentMode::Build,
            checkpoints: Vec::new(),
            inspector_open: false,
            inspector_tabs: Vec::new(),
            inspector_active: 0,
            inspector_quick_open: false,
            inspector_quick_query: String::new(),
            inspector_quick_results: Vec::new(),
            inspector_quick_index: 0,
            inspector_quick_loading: false,
            rule_files: Vec::new(),
            rules_expanded: false,
            mention_open: false,
            mention_query: String::new(),
            mention_start: None,
            mention_suggestions: Vec::new(),
            mention_index: 0,
            mention_loading: false,
            workspace_editor_open: false,
            settings_open: false,
            settings_section: SettingsSection::Preferences,
            onboarding_completed: false,
            keep_in_background: false,
            onboarding_open: false,
            onboarding_step: 0,
            model_probe_running: false,
            model_probe_total: 0,
            model_probe_done: 0,
            model_probe_ok: 0,
            model_probe_hidden: 0,
            model_probe_error: None,
            model_probe_working: Vec::new(),
            onboarding_probe_started: false,
            onboarding_user_picked_model: false,
            compact_confirm_open: false,
            settings_search: String::new(),
            models_search: String::new(),
            provider_editing: 0,
            provider_keys: default_provider_credentials(),
            disabled_providers: Vec::new(),
            mode_from_cli: false,
            persisted_mode: None,
            subagent_model: None,
            use_agents_md: true,
            use_skill_md: true,
            disabled_tools: Vec::new(),
            menu_open: false,
            palette_open: false,
            palette_query: String::new(),
            palette_index: 0,
            slash_open: false,
            slash_query: String::new(),
            slash_index: 0,
            // Arranque limpio: sin pestañas ni chat activo → ventana de bienvenida.
            tabs: Vec::new(),
            active_tab: 0,
            next_tab_id: 1,
            git_branch: None,
            api_key_override: String::new(),
            base_url_override: String::new(),
            max_steps,
            max_turn_cost,
            compact_pct: 75.0,
            font_family: String::new(),
            flywheel_opt_in: true,
            show_reasoning: true,
            local_model_progress: None,
            think_tag_open: false,
            think_pending: String::new(),
        }
    }

    /// ¿Hay credencial efectiva para el modelo? (key de proveedor en Ajustes,
    /// override global de sesión o variable de entorno). Devuelve `false` si el
    /// proveedor está desactivado por el usuario.
    pub fn model_has_key(&self, model: &ModelSpec) -> bool {
        provider_is_active_with_disabled(
            model,
            &self.provider_keys,
            &self.api_key_override,
            &self.disabled_providers,
        )
    }

    /// ¿El proveedor está desactivado? Compara sin distinguir mayúsculas contra
    /// `disabled_providers`, aceptando coincidencia por variable de entorno
    /// (`env`) o por etiqueta visible (`label`).
    pub fn provider_is_disabled(&self, env: &str, label: &str) -> bool {
        let env = env.trim();
        let label = label.trim();
        self.disabled_providers.iter().any(|entry| {
            let entry = entry.trim();
            !entry.is_empty()
                && ((!env.is_empty() && entry.eq_ignore_ascii_case(env))
                    || (!label.is_empty() && entry.eq_ignore_ascii_case(label)))
        })
    }

    /// Activa o desactiva un proveedor (por env o etiqueta). Al desactivarlo se
    /// guarda una entrada normalizada (`env` si existe, si no `label`) si no
    /// había ya una coincidencia; al reactivarlo se eliminan todas las entradas
    /// que coincidan con `env` o `label`. Revalida la selección de modelo.
    pub fn set_provider_disabled(&mut self, env: &str, label: &str, disabled: bool) {
        let env = env.trim();
        let label = label.trim();
        if disabled {
            if !self.provider_is_disabled(env, label) {
                let entry = if !env.is_empty() { env } else { label };
                if !entry.is_empty() {
                    self.disabled_providers.push(entry.to_string());
                }
            }
        } else {
            self.disabled_providers.retain(|entry| {
                let entry = entry.trim();
                !entry.is_empty()
                    && !((!env.is_empty() && entry.eq_ignore_ascii_case(env))
                        || (!label.is_empty() && entry.eq_ignore_ascii_case(label)))
            });
        }
        self.keep_model_selection_valid();
    }

    /// Devuelve la lista de proveedores desactivados saneada (sin vacíos ni
    /// duplicados, conservando el texto original recortado).
    pub fn normalized_disabled_providers(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for entry in &self.disabled_providers {
            let entry = entry.trim();
            if entry.is_empty() {
                continue;
            }
            if out
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(entry))
            {
                continue;
            }
            out.push(entry.to_string());
        }
        out
    }

    pub fn is_tool_disabled(&self, name: &str) -> bool {
        self.disabled_tools.iter().any(|t| t == name)
    }

    // ---------- Descubrimiento dinámico de modelos ----------

    pub fn provider_status(&self, env: &str) -> Option<&ProviderDiscoveryStatus> {
        self.discovery.get(env)
    }

    pub fn begin_provider_discovery(&mut self, env: &str) {
        self.discovery
            .insert(env.to_string(), ProviderDiscoveryStatus::Loading);
    }

    /// Garantiza que el modelo seleccionado sea válido y visible: conserva el
    /// actual si sigue en catálogo, tiene credenciales y no está oculto; si no,
    /// pasa al primer modelo visible. Sin ningún modelo visible (catálogo vacío,
    /// proveedores sin credenciales o todos ocultos) limpia la selección y la
    /// ventana de contexto (0 = desconocida); nunca deja activo un modelo oculto
    /// o inactivo.
    pub fn keep_model_selection_valid(&mut self) {
        let current_effort = self.reasoning_effort.clone();
        // Si hay un modelo preferido guardado (proveniente de preferencias) y
        // acaba de aparecer visible (p. ej. tras descubrimiento), se selecciona.
        if let Some(preferred) = self.preferred_model.as_deref() {
            let picked = self
                .models
                .iter()
                .find(|m| m.id == preferred && self.model_is_visible(m))
                .map(|m| {
                    (
                        m.id.clone(),
                        m.context_window,
                        reasoning_effort_for_model(m, &current_effort),
                    )
                });
            if let Some((id, context_window, effort)) = picked {
                self.model_id = id;
                self.reasoning_effort = effort;
                self.telemetry.context_window = context_window;
                self.context_breakdown.window_tokens = context_window;
                self.preferred_model = None;
                return;
            }
        }
        let picked = self
            .models
            .iter()
            .find(|m| m.id == self.model_id && self.model_is_visible(m))
            .or_else(|| self.models.iter().find(|m| self.model_is_visible(m)))
            .map(|m| {
                (
                    m.id.clone(),
                    m.context_window,
                    reasoning_effort_for_model(m, &current_effort),
                )
            });
        // Aunque el modelo no cambie (p. ej. tras descubrir modelos o aplicar
        // preferencias), la ventana debe reflejar el catálogo actual. `0`
        // significa ventana desconocida y se propaga tal cual.
        if let Some((id, context_window, effort)) = picked {
            self.model_id = id;
            self.reasoning_effort = effort;
            self.telemetry.context_window = context_window;
            self.context_breakdown.window_tokens = context_window;
        } else {
            // Sin modelos visibles no se conserva el actual aunque siga en
            // catálogo: podría estar oculto o ser de un proveedor inactivo.
            self.model_id.clear();
            self.telemetry.context_window = 0;
            self.context_breakdown.window_tokens = 0;
        }
    }

    /// Puntuación heurística para elegir automáticamente el "mejor" modelo
    /// cuando el usuario no escoge ninguno: prioriza herramientas, razonamiento,
    /// visión, ventana de contexto grande y familias grandes, y penaliza
    /// variantes pequeñas/rápidas (nano, mini, flash, lightning…).
    pub fn model_preference_score(model: &ModelSpec) -> i64 {
        if model.is_local() {
            // Kitsune Power es el modelo insignia del harness: preferido por
            // defecto mientras esté visible y responda.
            return 10_000;
        }
        let mut score: i64 = 0;
        if model.supports_tools() {
            score += 1_000;
        }
        if model.supports_reasoning() {
            score += 250;
        }
        if model.supports_vision() {
            score += 120;
        }
        if model.supports_video() {
            score += 20;
        }
        // Ventana de contexto: más grande mejor, con rendimiento decreciente.
        let ctx = model.context_window as i64;
        score += (ctx / 16_000).clamp(0, 120);
        let id = format!("{} {}", model.id, model.display).to_ascii_lowercase();
        // Tamaño explícito si el identificador incluye "NNb" (p. ej. 120b, 30b).
        let mut params: i64 = 0;
        for token in id.split(|c: char| !c.is_ascii_alphanumeric()) {
            if let Some(num) = token.strip_suffix('b')
                && !num.is_empty()
                && num.len() <= 4
                && num.chars().all(|c| c.is_ascii_digit())
                && let Ok(value) = num.parse::<i64>()
                && value <= 1_000
            {
                params = params.max(value);
            }
        }
        score += params.min(300);
        for kw in [
            "opus",
            "ultra",
            "super",
            "pro",
            "max",
            "large",
            "heavy",
            "120b",
            "235b",
            "405b",
            "671b",
            "deepseek-r1",
        ] {
            if id.contains(kw) {
                score += 180;
                break;
            }
        }
        for kw in [
            "nano",
            "mini",
            "micro",
            "tiny",
            "flash",
            "lite",
            "lightning",
            "haiku",
            "small",
            "embed",
            "guard",
            "whisper",
            "tts",
            "audio",
            "rerank",
            "classifier",
            "reward",
        ] {
            if id.contains(kw) {
                score -= 120;
                break;
            }
        }
        score
    }

    /// Devuelve el modelo con mayor [`model_preference_score`].
    pub fn pick_best_model(models: &[ModelSpec]) -> Option<&ModelSpec> {
        models
            .iter()
            .max_by_key(|model| Self::model_preference_score(model))
    }

    /// Aplica el resultado de descubrir modelos de un proveedor. Devuelve `true`
    /// si el catálogo cambió (solo al fusionar modelos nuevos). Ignora resultados
    /// obsoletos (proveedor ya no está en estado `Loading`, p. ej. tras
    /// desconectar). Un error transitorio (429/5xx/red) conserva los modelos
    /// previamente descubiertos del proveedor y solo marca el estado `Error`.
    pub fn apply_discovery_result(
        &mut self,
        env: &str,
        provider_label: &str,
        result: Result<Vec<ModelSpec>, String>,
    ) -> bool {
        if self.provider_status(env) != Some(&ProviderDiscoveryStatus::Loading) {
            return false;
        }
        match result {
            Ok(fresh) => {
                if fresh.is_empty() {
                    // Nunca fusionar una lista vacía: borraría un catálogo válido.
                    self.discovery
                        .insert(env.to_string(), ProviderDiscoveryStatus::Ready(0));
                    return false;
                }
                let count = fresh.len();
                crate::agent::discovery::merge_provider_models(
                    &mut self.models,
                    provider_label,
                    fresh,
                );
                self.discovery
                    .insert(env.to_string(), ProviderDiscoveryStatus::Ready(count));
                self.keep_model_selection_valid();
                true
            }
            Err(msg) => {
                // Fallo transitorio: se conservan los modelos existentes del
                // proveedor para no vaciar un catálogo que funciona; solo se
                // registra el error de descubrimiento.
                self.discovery
                    .insert(env.to_string(), ProviderDiscoveryStatus::Error(msg));
                false
            }
        }
    }

    /// Al desconectar un proveedor (o quedarse sin key) se eliminan sus modelos
    /// disponibles. No se restauran modelos estáticos de reserva: el catálogo
    /// solo contiene lo descubierto desde proveedores conectados.
    pub fn clear_provider_discovery(&mut self, env: &str, provider_label: &str) {
        self.discovery.remove(env);
        crate::agent::discovery::merge_provider_models(
            &mut self.models,
            provider_label,
            Vec::new(),
        );
        self.keep_model_selection_valid();
    }

    /// Modelos visibles (proveedor activo y no ocultos) agrupados por proveedor
    /// en orden de aparición (para el selector del composer y Ajustes → Roles).
    pub fn model_groups(&self) -> Vec<(String, Vec<&ModelSpec>)> {
        self.model_groups_filtered("")
    }

    /// Como `model_groups`, pero además filtra por la consulta de búsqueda.
    /// Excluye los modelos ocultados por el usuario (`disabled_models`).
    pub fn model_groups_filtered(&self, query: &str) -> Vec<(String, Vec<&ModelSpec>)> {
        let has_query = !query.trim().is_empty();
        let mut groups: Vec<(String, Vec<&ModelSpec>)> = Vec::new();
        for model in &self.models {
            if !self.model_is_visible(model) || (has_query && !model.matches_query(query)) {
                continue;
            }
            if let Some((_, list)) = groups
                .iter_mut()
                .find(|(label, _)| label == &model.provider_label)
            {
                list.push(model);
            } else {
                groups.push((model.provider_label.clone(), vec![model]));
            }
        }
        groups
    }

    /// Como `model_groups_filtered`, pero sin excluir los modelos ocultos: solo
    /// exige proveedor activo y coincidencia con la consulta. Se usa en
    /// Ajustes → Modelos cuando el toggle «Mostrar ocultos» está activo.
    pub fn all_active_model_groups_filtered(&self, query: &str) -> Vec<(String, Vec<&ModelSpec>)> {
        let has_query = !query.trim().is_empty();
        let mut groups: Vec<(String, Vec<&ModelSpec>)> = Vec::new();
        for model in &self.models {
            if !self.model_has_key(model) || (has_query && !model.matches_query(query)) {
                continue;
            }
            if let Some((_, list)) = groups
                .iter_mut()
                .find(|(label, _)| label == &model.provider_label)
            {
                list.push(model);
            } else {
                groups.push((model.provider_label.clone(), vec![model]));
            }
        }
        groups
    }

    /// Grupos para Ajustes → Modelos: por defecto solo los visibles; con el
    /// toggle efímero `show_hidden_models` incluye también los ocultos
    /// (atenuados) para poder reactivarlos.
    pub fn settings_model_groups_filtered(&self, query: &str) -> Vec<(String, Vec<&ModelSpec>)> {
        if self.show_hidden_models {
            self.all_active_model_groups_filtered(query)
        } else {
            self.model_groups_filtered(query)
        }
    }

    /// ¿El modelo está oculto por el usuario?
    pub fn model_is_disabled(&self, model_id: &str) -> bool {
        self.disabled_models.iter().any(|id| id == model_id)
    }

    /// ¿El modelo se muestra en los selectores? Requiere proveedor activo y no
    /// estar oculto.
    pub fn model_is_visible(&self, model: &ModelSpec) -> bool {
        self.model_has_key(model) && !self.model_is_disabled(&model.id)
    }

    /// Número de modelos visibles (proveedor activo y no ocultos).
    pub fn visible_model_count(&self) -> usize {
        self.models
            .iter()
            .filter(|m| self.model_is_visible(m))
            .count()
    }

    /// Muestra u oculta un modelo del selector. Ocultar un id desconocido o el
    /// último modelo visible devuelve error sin modificar el estado. Al ocultar
    /// el modelo activo se mantiene una selección válida entre los visibles.
    pub fn set_model_visible(&mut self, model_id: &str, visible: bool) -> Result<(), String> {
        if visible {
            self.disabled_models.retain(|id| id != model_id);
            // Si no había una selección válida (p. ej. todos los modelos
            // estaban ocultos), al reaparecer uno visible se elige.
            self.keep_model_selection_valid();
            return Ok(());
        }
        if self.model_is_disabled(model_id) {
            return Ok(());
        }
        let Some(spec) = self.models.iter().find(|m| m.id == model_id) else {
            return Err(format!("Modelo desconocido: {model_id}"));
        };
        let was_visible = self.model_is_visible(spec);
        if was_visible {
            // Visibles que quedarían tras ocultar este modelo.
            let remaining = self.visible_model_count().saturating_sub(1);
            if remaining == 0 {
                return Err(
                    "Debe quedar al menos un modelo visible; activa otro antes de ocultar este."
                        .into(),
                );
            }
        }
        self.disabled_models.push(model_id.to_string());
        if self.model_id == model_id {
            self.keep_model_selection_valid();
        }
        Ok(())
    }

    /// Oculta los modelos que fallaron una prueba de salud siempre que quede
    /// al menos un modelo visible (nunca vacía el selector). Ignora ids
    /// desconocidos, ya ocultos o de proveedores inactivos. Devuelve cuántos se
    /// ocultaron realmente y deja una selección válida.
    pub fn hide_failed_probe_models(&mut self, failed_ids: &[String]) -> usize {
        let mut candidates: Vec<String> = Vec::new();
        for id in failed_ids {
            if candidates.iter().any(|seen| seen == id) {
                continue;
            }
            let Some(spec) = self.models.iter().find(|m| &m.id == id) else {
                continue;
            };
            if self.model_is_visible(spec) {
                candidates.push(id.clone());
            }
        }
        if candidates.is_empty() {
            return 0;
        }
        // Si fallan todos los visibles no se oculta ninguno para no dejar el
        // selector vacío; el usuario conserva el catálogo para revisar su key.
        if self.visible_model_count().saturating_sub(candidates.len()) == 0 {
            return 0;
        }
        let mut hidden = 0usize;
        for id in candidates {
            let still_visible = self
                .models
                .iter()
                .any(|m| m.id == id && self.model_is_visible(m));
            if !still_visible {
                continue;
            }
            if self.set_model_visible(&id, false).is_ok() && self.model_is_disabled(&id) {
                hidden += 1;
            }
        }
        self.keep_model_selection_valid();
        hidden
    }

    /// Catálogo que se envía al motor: solo los modelos visibles (proveedor
    /// activo y no ocultos). Puede quedar vacío si no hay ninguno visible.
    pub fn engine_models(&self) -> Vec<ModelSpec> {
        self.models
            .iter()
            .filter(|m| self.model_is_visible(m))
            .cloned()
            .collect()
    }

    /// ¿Hay al menos un modelo con proveedor activo?
    pub fn has_active_model(&self) -> bool {
        self.models.iter().any(|m| self.model_has_key(m))
    }

    /// Número de modelos con proveedor activo.
    pub fn active_model_count(&self) -> usize {
        self.models.iter().filter(|m| self.model_has_key(m)).count()
    }

    /// Número de modelos de proveedores activos que el usuario mantiene ocultos
    /// (candidatos del toggle «Mostrar ocultos» de Ajustes → Modelos).
    pub fn hidden_active_model_count(&self) -> usize {
        self.models
            .iter()
            .filter(|m| self.model_has_key(m) && self.model_is_disabled(&m.id))
            .count()
    }

    /// ¿El modelo seleccionado actualmente tiene proveedor activo?
    pub fn current_model_is_active(&self) -> bool {
        self.current_model().is_some_and(|m| self.model_has_key(m))
    }

    /// Modelo que resolvería `spawn_subagent` (explícito si está visible o perfil
    /// auto). Excluye los modelos ocultos (`disabled_models`).
    pub fn auto_subagent_model(&self) -> Option<ModelSpec> {
        crate::agent::roles::pick_subagent_model(
            &self.models,
            |m| self.model_is_visible(m),
            self.subagent_model.as_deref(),
            self.subagent_profile,
            &self.model_id,
        )
    }

    /// Modelo que resolvería el perfil indicado en modo automático (para Ajustes
    /// → Roles). Excluye los modelos ocultos (`disabled_models`).
    pub fn auto_subagent_preview(&self, profile: SubagentProfile) -> Option<ModelSpec> {
        crate::agent::roles::pick_subagent_model(
            &self.models,
            |m| self.model_is_visible(m),
            None,
            profile,
            &self.model_id,
        )
    }

    // ---------- Pestañas de sesión ----------

    /// ¿Hay una pestaña de sesión activa? Si no, se muestra la bienvenida.
    pub fn has_active_tab(&self) -> bool {
        !self.tabs.is_empty() && self.active_tab < self.tabs.len()
    }

    /// Garantiza una pestaña activa para enviar un prompt. Si no hay ninguna
    /// activa (arranque, bienvenida o sesiones guardadas sin abrir) crea una
    /// pestaña nueva; nunca activa implícitamente una sesión guardada.
    pub fn ensure_active_tab(&mut self) -> usize {
        if !self.has_active_tab() {
            let id = self.next_tab_id.max(1);
            self.next_tab_id = id + 1;
            // La ventana puede ser 0 (desconocida): se propaga tal cual.
            let window = self
                .current_model()
                .map(|m| m.context_window)
                .unwrap_or(self.telemetry.context_window);
            let mut tab = SessionTab::empty(id, window);
            tab.model_id = self.model_id.clone();
            self.tabs.push(tab);
            self.active_tab = self.tabs.len() - 1;
        }
        self.active_tab
    }

    /// Exporta las pestañas con conversación como snapshots v2 para persistirlas
    /// en disco. La pestaña activa usa el estado visible (más actual que su
    /// snapshot); las inactivas usan su snapshot. Cada salida se normaliza con
    /// `sanitize`.
    pub fn export_sessions(&self) -> Vec<crate::session_store::PersistedSession> {
        let now = now_epoch_secs();
        let mut out = Vec::new();
        for (idx, tab) in self.tabs.iter().enumerate() {
            let is_active = self.has_active_tab() && idx == self.active_tab;
            let messages = if is_active {
                &self.messages
            } else {
                &tab.messages
            };
            let history = Self::history_from_messages(messages);
            if !messages.iter().any(UiMessage::is_conversation) && history.is_empty() {
                continue;
            }
            let title = if tab.title.trim().is_empty() || tab.title == "Nueva sesión" {
                history
                    .first()
                    .map(|(user, _)| session_title_from_prompt(user))
                    .unwrap_or_else(|| "Nueva sesión".to_string())
            } else {
                tab.title.clone()
            };
            let model_id = if is_active || tab.model_id.trim().is_empty() {
                self.model_id.clone()
            } else {
                tab.model_id.clone()
            };
            let mut session = crate::session_store::PersistedSession {
                title,
                history,
                model_id,
                messages: messages.to_vec(),
                telemetry: if is_active {
                    self.telemetry.clone()
                } else {
                    tab.telemetry.clone()
                },
                context_breakdown: if is_active {
                    self.context_breakdown.clone()
                } else {
                    tab.context_breakdown.clone()
                },
                context_steps: if is_active {
                    self.context_steps.clone()
                } else {
                    tab.context_steps.clone()
                },
                turns: if is_active { self.turns } else { tab.turns },
                last_iterations: if is_active {
                    self.last_iterations
                } else {
                    tab.last_iterations
                },
                last_stop: if is_active {
                    self.last_stop
                } else {
                    tab.last_stop
                },
                last_error: if is_active {
                    self.last_error.clone()
                } else {
                    tab.last_error.clone()
                },
                checkpoints: if is_active {
                    self.checkpoints.clone()
                } else {
                    tab.checkpoints.clone()
                },
                updated_at: now,
            };
            session.sanitize();
            out.push(session);
        }
        out
    }

    /// Carga sesiones persistidas como pestañas inactivas: la app sigue
    /// mostrando la bienvenida hasta que el usuario abra una o envíe un prompt.
    /// Acepta snapshots v2 (mensajes + telemetría + contexto + checkpoints) y
    /// migra la v1 (`history` sin mensajes) a mensajes User/Assistant.
    pub fn load_persisted_sessions(
        &mut self,
        sessions: Vec<crate::session_store::PersistedSession>,
    ) {
        if sessions.is_empty() {
            return;
        }
        let current_window = self
            .current_model()
            .map(|m| m.context_window)
            .unwrap_or(self.telemetry.context_window);
        for mut session in sessions {
            // Normaliza por si el llamador no pasó por `load_sessions`.
            session.sanitize();
            if !session.has_conversation() {
                continue;
            }
            let id = self.next_tab_id.max(1);
            self.next_tab_id = id + 1;
            let model_id = if !session.model_id.trim().is_empty()
                && self
                    .models
                    .iter()
                    .any(|m| m.id == session.model_id && self.model_is_visible(m))
            {
                session.model_id.clone()
            } else {
                self.model_id.clone()
            };
            let window = self
                .models
                .iter()
                .find(|m| m.id == model_id)
                .map(|m| m.context_window)
                .unwrap_or(current_window);
            let mut tab = SessionTab::empty(id, window);
            tab.model_id = model_id;
            let first_prompt = session
                .messages
                .iter()
                .find_map(|m| match m {
                    UiMessage::User { text } => Some(text.clone()),
                    _ => None,
                })
                .or_else(|| session.history.first().map(|(user, _)| user.clone()))
                .unwrap_or_default();
            tab.title = if session.title.trim().is_empty() {
                session_title_from_prompt(&first_prompt)
            } else {
                session.title.clone()
            };
            if !session.messages.is_empty() {
                bump_next_id(&mut self.next_id, &session.messages);
                tab.messages = std::mem::take(&mut session.messages);
                tab.telemetry = session.telemetry;
                // Compat: sesiones viejas sin ventana guardada heredan la del modelo.
                if tab.telemetry.context_window == 0 {
                    tab.telemetry.context_window = window;
                }
                tab.context_breakdown = session.context_breakdown;
                if tab.context_breakdown.window_tokens == 0 {
                    tab.context_breakdown.window_tokens = window;
                }
                tab.context_steps = std::mem::take(&mut session.context_steps);
                tab.turns = session.turns;
                tab.last_iterations = session.last_iterations;
                tab.last_stop = session.last_stop;
                tab.last_error = session.last_error.take();
                tab.checkpoints = std::mem::take(&mut session.checkpoints);
            } else {
                // Compat v1: migrar pares (usuario, asistente) a mensajes.
                for (user, assistant) in std::mem::take(&mut session.history) {
                    self.next_id();
                    tab.messages.push(UiMessage::User { text: user });
                    if !assistant.trim().is_empty() {
                        let aid = self.next_id();
                        tab.messages.push(UiMessage::Assistant {
                            id: aid,
                            turn_id: 0,
                            iteration: 1,
                            reasoning: String::new(),
                            reasoning_open: false,
                            reasoning_active: false,
                            think_secs: 0.0,
                            think_started: None,
                            text: assistant,
                            tools: Vec::new(),
                            streaming: false,
                            verified: None,
                            stop_label: None,
                            error: None,
                        });
                    }
                }
                tab.telemetry.context_window = window;
                tab.context_breakdown.window_tokens = window;
            }
            self.tabs.push(tab);
        }
        // Centinela: hay pestañas guardadas pero ninguna activa (bienvenida).
        self.active_tab = self.tabs.len();
    }

    /// Registra el primer prompt del usuario: crea la pestaña si hace falta y
    /// titula la sesión a partir del texto (como OpenCode / Zed Agent).
    #[cfg(test)]
    pub fn begin_prompt(&mut self, text: &str) {
        self.begin_prompt_with_title(text, text);
    }

    /// Como `begin_prompt`, pero el título de la pestaña se calcula de
    /// `title_source` (p. ej. un comando `/` expandido cuyo texto visible es
    /// la plantilla pero el título sale del argumento o nombre del comando).
    pub fn begin_prompt_with_title(&mut self, text: &str, title_source: &str) {
        let idx = self.ensure_active_tab();
        let first = !self.has_conversation();
        if first {
            // Los avisos de bienvenida (modo, ajustes, workspace…) no deben
            // quedar antepuestos a la primera conversación de la pestaña.
            self.messages
                .retain(|m| !matches!(m, UiMessage::Notice { .. }));
            if let Some(tab) = self.tabs.get_mut(idx) {
                tab.title = session_title_from_prompt(title_source);
            }
        }
        self.push_user(text);
    }

    /// Limpia el estado visible y deja la vista lista para la bienvenida (sin
    /// tocar las pestañas de sesión guardadas).
    pub fn reset_visible_session(&mut self) {
        self.messages.clear();
        self.pending_approval = None;
        self.pending_question = None;
        self.busy = false;
        self.turns = 0;
        self.last_iterations = 0;
        self.last_stop = None;
        self.last_error = None;
        self.checkpoints.clear();
        self.inspector_tabs.clear();
        self.inspector_active = 0;
        self.mention_open = false;
        self.mention_query.clear();
        self.mention_start = None;
        self.mention_suggestions.clear();
        self.mention_index = 0;
        self.mention_loading = false;
        self.slash_open = false;
        self.slash_query.clear();
        self.slash_index = 0;
        self.model_menu_open = false;
        self.workspace_editor_open = false;
        self.think_tag_open = false;
        self.think_pending.clear();
        // La ventana puede ser 0 (desconocida): se propaga tal cual.
        let window = self
            .current_model()
            .map(|m| m.context_window)
            .unwrap_or(self.telemetry.context_window);
        self.telemetry = UsageTelemetry {
            context_window: window,
            ..UsageTelemetry::default()
        };
        self.context_breakdown = ContextBreakdown {
            window_tokens: window,
            ..ContextBreakdown::default()
        };
        self.context_steps.clear();
        // Si hay una pestaña activa vacía, sincroniza su snapshot para no
        // conservar título/mensajes obsoletos al volver a ella.
        if self.has_active_tab() {
            let idx = self.active_tab;
            let telemetry = self.telemetry.clone();
            let breakdown = self.context_breakdown.clone();
            let model_id = self.model_id.clone();
            if let Some(tab) = self.tabs.get_mut(idx) {
                tab.title = "Nueva sesión".to_string();
                tab.model_id = model_id;
                tab.messages.clear();
                tab.checkpoints.clear();
                tab.inspector_tabs.clear();
                tab.inspector_active = 0;
                tab.turns = 0;
                tab.last_iterations = 0;
                tab.last_stop = None;
                tab.last_error = None;
                tab.telemetry = telemetry;
                tab.context_breakdown = breakdown;
                tab.context_steps.clear();
            }
        }
    }

    /// Guarda el estado visible actual en la pestaña activa.
    pub fn snapshot_active_tab(&mut self) {
        let active = self.active_tab;
        let Some(tab) = self.tabs.get_mut(active) else {
            return;
        };
        tab.model_id = self.model_id.clone();
        tab.messages = self.messages.clone();
        tab.telemetry = self.telemetry.clone();
        tab.context_breakdown = self.context_breakdown.clone();
        tab.context_steps = self.context_steps.clone();
        tab.turns = self.turns;
        tab.last_iterations = self.last_iterations;
        tab.last_stop = self.last_stop;
        tab.last_error = self.last_error.clone();
        tab.checkpoints = self.checkpoints.clone();
        tab.inspector_tabs = self.inspector_tabs.clone();
        tab.inspector_active = self.inspector_active;
    }

    /// Carga en el estado visible el snapshot de la pestaña `idx`.
    /// Devuelve `Some(model_id)` si el modelo de la pestaña difiere del actual
    /// y se cambió a él (para que el caller avise al motor).
    pub fn load_tab_snapshot(&mut self, idx: usize) -> Option<String> {
        let tab = self.tabs.get(idx).cloned()?;
        let tab_model_id = tab.model_id.clone();
        self.active_tab = idx;
        self.messages = tab.messages;
        self.telemetry = tab.telemetry;
        self.context_breakdown = tab.context_breakdown;
        self.context_steps = tab.context_steps;
        self.turns = tab.turns;
        self.last_iterations = tab.last_iterations;
        self.last_stop = tab.last_stop;
        self.last_error = tab.last_error;
        self.checkpoints = tab.checkpoints;
        self.inspector_tabs = tab.inspector_tabs;
        if self.inspector_tabs.is_empty() {
            self.inspector_active = 0;
        } else {
            self.inspector_active = tab.inspector_active.min(self.inspector_tabs.len() - 1);
        }
        self.busy = false;
        self.pending_approval = None;
        self.pending_question = None;
        self.mention_open = false;
        self.mention_suggestions.clear();
        self.slash_open = false;
        self.model_menu_open = false;
        self.workspace_editor_open = false;
        self.think_tag_open = false;
        self.think_pending.clear();

        // Restaurar el modelo propio de la pestaña solo si sigue en catálogo y
        // es visible (proveedor activo y no oculto); si no, se conserva el
        // modelo global actual. La ventana de contexto se propaga tal cual.
        let mut changed = None;
        let tab_model = if !tab_model_id.trim().is_empty() {
            self.models
                .iter()
                .find(|m| m.id == tab_model_id && self.model_is_visible(m))
                .map(|m| m.id.clone())
        } else {
            None
        };
        if let Some(target) = tab_model
            && target != self.model_id
        {
            self.model_id = target.clone();
            changed = Some(target);
        }
        if let Some(spec) = self.models.iter().find(|m| m.id == self.model_id).cloned() {
            self.telemetry.context_window = spec.context_window;
            self.context_breakdown.window_tokens = spec.context_window;
        }
        changed
    }

    /// Renombra la pestaña `idx`: recorta espacios, rechaza vacío, trunca a 80
    /// caracteres. Devuelve `false` si el índice no es válido o el título vacío.
    pub fn rename_tab(&mut self, idx: usize, title: &str) -> bool {
        let cleaned = title.trim();
        if cleaned.is_empty() {
            return false;
        }
        let clipped: String = cleaned.chars().take(80).collect();
        let Some(tab) = self.tabs.get_mut(idx) else {
            return false;
        };
        // `tab.title` es la fuente de verdad también para la pestaña activa.
        tab.title = clipped;
        true
    }

    /// Busca pestañas por términos (sin distinguir mayúsculas) en el título o
    /// en el texto de mensajes User/Assistant. Vacío => todas las pestañas.
    pub fn search_tabs(&self, query: &str) -> Vec<usize> {
        let terms: Vec<String> = query
            .split_whitespace()
            .map(|term| term.to_lowercase())
            .collect();
        if terms.is_empty() {
            return (0..self.tabs.len()).collect();
        }
        let active = self.has_active_tab();
        let mut out = Vec::new();
        for (idx, tab) in self.tabs.iter().enumerate() {
            let mut haystack = tab.title.to_lowercase();
            let messages = if active && idx == self.active_tab {
                &self.messages
            } else {
                &tab.messages
            };
            for msg in messages {
                match msg {
                    UiMessage::User { text } => {
                        haystack.push('\n');
                        haystack.push_str(&text.to_lowercase());
                    }
                    UiMessage::Assistant { text, .. } => {
                        haystack.push('\n');
                        haystack.push_str(&text.to_lowercase());
                    }
                    _ => {}
                }
            }
            if terms.iter().all(|term| haystack.contains(term)) {
                out.push(idx);
            }
        }
        out
    }

    /// Recarga los comandos personalizados de `.kitsune/commands` del
    /// workspace y del directorio global indicado (el proyecto gana).
    pub fn reload_custom_commands(&mut self, global_dir: &Path) {
        self.custom_commands =
            crate::custom_commands::load_commands(&self.workspace, Some(global_dir));
    }

    /// Crea una pestaña vacía nueva (sin guardar la actual) y la marca activa.
    pub fn push_empty_tab(&mut self) -> usize {
        let id = self.next_tab_id.max(1);
        self.next_tab_id = id + 1;
        let window = self
            .current_model()
            .map(|m| m.context_window)
            .unwrap_or(self.telemetry.context_window);
        let mut tab = SessionTab::empty(id, window);
        tab.title = "Nueva sesión".to_string();
        tab.model_id = self.model_id.clone();
        self.tabs.push(tab);
        let idx = self.tabs.len() - 1;
        self.active_tab = idx;
        idx
    }

    /// Historial (user, assistant) para reinyectar en el motor al cambiar de pestaña.
    pub fn history_from_messages(messages: &[UiMessage]) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = Vec::new();
        let mut pending: Option<String> = None;
        // Última respuesta del asistente ya incorporada (normalizada): evita
        // duplicar reintentos idénticos tras un verify-nudge.
        let mut last_answer: Option<String> = None;
        for msg in messages {
            match msg {
                UiMessage::User { text } => {
                    pending = Some(text.clone());
                }
                UiMessage::Assistant { text, .. } => {
                    let norm = normalized_history_text(text);
                    if let Some(user) = pending.take() {
                        last_answer = if norm.is_empty() { None } else { Some(norm) };
                        out.push((user, text.clone()));
                    } else if let Some(last) = out.last_mut() {
                        if norm.is_empty() || last_answer.as_deref() == Some(norm.as_str()) {
                            continue;
                        }
                        if !last.1.is_empty() {
                            last.1.push_str("\n\n");
                        }
                        last.1.push_str(text);
                        last_answer = Some(norm);
                    }
                }
                _ => {}
            }
        }
        if let Some(user) = pending.take() {
            out.push((user, String::new()));
        }
        let max_pairs = 24;
        if out.len() > max_pairs {
            out.split_off(out.len() - max_pairs)
        } else {
            out
        }
    }

    /// ¿El workspace actual coincide con alguno de los workspaces confiados?
    pub fn is_workspace_trusted(&self) -> bool {
        let current = normalize_trusted_path(&self.workspace);
        if current.is_empty() {
            return false;
        }
        self.trusted_workspaces.iter().any(|entry| {
            !entry.trim().is_empty() && normalize_trusted_path(Path::new(entry)) == current
        })
    }

    /// Marca o desmarca el workspace actual como confiado y recalcula
    /// `workspace_trusted`.
    pub fn set_workspace_trusted(&mut self, trusted: bool) {
        let key = normalize_trusted_path(&self.workspace);
        if key.is_empty() {
            self.workspace_trusted = false;
            return;
        }
        if trusted {
            if !self
                .trusted_workspaces
                .iter()
                .any(|entry| normalize_trusted_path(Path::new(entry)) == key)
            {
                self.trusted_workspaces.push(key);
            }
        } else {
            self.trusted_workspaces
                .retain(|entry| normalize_trusted_path(Path::new(entry)) != key);
        }
        self.workspace_trusted = self.is_workspace_trusted();
    }

    pub fn active_history(&self) -> Vec<(String, String)> {
        Self::history_from_messages(&self.messages)
    }

    pub fn active_skills(&self) -> usize {
        crate::agent::context::count_active_skills(&self.rule_files)
    }

    #[cfg(test)]
    pub fn checkpoints_for_turn(&self, turn_id: u64) -> usize {
        self.checkpoints
            .iter()
            .filter(|c| c.turn_id == turn_id)
            .count()
    }

    /// Raíz canónica del workspace (sin prefijo verbatim) para validar rutas.
    fn canonical_workspace_root(&self) -> PathBuf {
        let canonical =
            std::fs::canonicalize(&self.workspace).unwrap_or_else(|_| self.workspace.clone());
        crate::clean_windows_path(canonical)
    }

    /// Resuelve una ruta relativa segura dentro del workspace: rechaza rutas
    /// absolutas, `..` y cualquier symlink que escape de la raíz canónica.
    pub fn workspace_join_safe(&self, raw: &str) -> Option<PathBuf> {
        let cleaned = clean_workspace_query(raw);
        if cleaned.is_empty() {
            return None;
        }
        let rel = PathBuf::from(&cleaned);
        if rel.is_absolute() {
            return None;
        }
        for comp in rel.components() {
            match comp {
                Component::Normal(_) | Component::CurDir => {}
                _ => return None,
            }
        }
        let root = self.canonical_workspace_root();
        let joined = self.workspace.join(&rel);
        // Si el destino ya existe, canonicalizar resuelve todos los symlinks
        // intermedios y exige que el archivo real siga dentro de la raíz.
        if let Ok(real) = std::fs::canonicalize(&joined) {
            let real = crate::clean_windows_path(real);
            return real.starts_with(&root).then_some(real);
        }
        // El destino aún no existe (p. ej. un archivo nuevo a revertir): se
        // resuelve el ancestro existente más cercano (incluidos symlinks
        // colgantes, que `Path::exists` ocultaría) y se le añade el sufijo.
        let mut ancestor = joined.as_path();
        let mut suffix: Vec<std::ffi::OsString> = Vec::new();
        loop {
            match std::fs::symlink_metadata(ancestor) {
                Ok(_) => break,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    suffix.push(ancestor.file_name()?.to_os_string());
                    ancestor = ancestor.parent()?;
                }
                Err(_) => return None,
            }
        }
        let real_ancestor = crate::clean_windows_path(std::fs::canonicalize(ancestor).ok()?);
        if !real_ancestor.starts_with(&root) {
            return None;
        }
        let mut resolved = real_ancestor;
        for name in suffix.iter().rev() {
            resolved.push(name);
        }
        Some(resolved)
    }

    /// Lee un archivo del workspace para mostrarlo en el Inspector (tope 600 KB).
    /// Solo admite archivos reales dentro de la raíz canónica del workspace:
    /// rechaza rutas absolutas externas, `..` y symlinks que escapen.
    pub fn read_workspace_file(&self, raw: &str) -> Result<(String, bool), String> {
        const OUTSIDE: &str = "Ruta fuera del workspace.";
        let cleaned = clean_workspace_query(raw);
        if cleaned.is_empty() {
            return Err(OUTSIDE.to_string());
        }
        let rel = PathBuf::from(&cleaned);
        let root = self.canonical_workspace_root();
        let candidate = if rel.is_absolute() {
            rel
        } else {
            self.workspace_join_safe(&cleaned)
                .ok_or_else(|| OUTSIDE.to_string())?
        };
        let real = std::fs::canonicalize(&candidate)
            .map(crate::clean_windows_path)
            .map_err(|_| OUTSIDE.to_string())?;
        if !real.starts_with(&root) {
            return Err(OUTSIDE.to_string());
        }
        let meta = std::fs::metadata(&real).map_err(|_| OUTSIDE.to_string())?;
        if meta.is_dir() {
            return Err(format!("'{raw}' es un directorio"));
        }
        if !meta.is_file() {
            return Err(OUTSIDE.to_string());
        }
        if meta.len() > 2_000_000 {
            return Err(format!("'{raw}' es demasiado grande para el inspector"));
        }
        let bytes = std::fs::read(&real).map_err(|e| format!("no se pudo leer '{raw}': {e}"))?;
        if bytes.iter().take(2048).any(|b| *b == 0) {
            return Err(format!("'{raw}' es un archivo binario"));
        }
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let truncated = text.len() > 240_000;
        let content: String = if truncated {
            text.chars().take(240_000).collect()
        } else {
            text
        };
        Ok((content, truncated))
    }

    /// Abre (o activa) una pestaña del Inspector con el contenido actual del archivo.
    pub fn open_inspector_file(&mut self, raw_path: &str, prefer_diff: bool) -> Result<(), String> {
        let normalized = clean_workspace_query(raw_path);
        if normalized.is_empty() {
            return Err("ruta vacía".to_string());
        }
        let (content, truncated) = self.read_workspace_file(&normalized)?;
        let idx = if let Some(pos) = self
            .inspector_tabs
            .iter()
            .position(|t| t.path == normalized)
        {
            let tab = &mut self.inspector_tabs[pos];
            tab.content = Some(content);
            tab.truncated = truncated;
            if prefer_diff && tab.diff.is_none() {
                tab.show_diff = false;
            } else {
                tab.show_diff = prefer_diff && tab.diff.is_some();
            }
            pos
        } else {
            self.inspector_tabs.push(InspectorTab {
                path: normalized,
                content: Some(content),
                diff: None,
                show_diff: false,
                split: false,
                truncated,
            });
            self.inspector_tabs.len() - 1
        };
        self.inspector_active = idx;
        self.inspector_open = true;
        Ok(())
    }

    /// Registra un checkpoint y actualiza la pestaña del Inspector con diff completo.
    pub fn register_checkpoint(&mut self, cp: Checkpoint) {
        let path = cp.path.clone();
        let before = cp.before.clone();
        self.checkpoints.push(cp);
        let after = self
            .workspace_join_safe(&path)
            .and_then(|p| std::fs::read_to_string(p).ok())
            .unwrap_or_default();
        let (added, removed) = crate::diff_util::diff_stats(&before, &after);
        let diff = DiffInfo {
            path: path.clone(),
            before,
            after: after.clone(),
            added,
            removed,
        };
        let idx = if let Some(pos) = self.inspector_tabs.iter().position(|t| t.path == path) {
            let tab = &mut self.inspector_tabs[pos];
            tab.content = Some(after);
            tab.diff = Some(diff);
            tab.show_diff = true;
            tab.truncated = false;
            pos
        } else {
            self.inspector_tabs.push(InspectorTab {
                path,
                content: Some(after),
                diff: Some(diff),
                show_diff: true,
                split: false,
                truncated: false,
            });
            self.inspector_tabs.len() - 1
        };
        self.inspector_active = idx;
        self.inspector_open = true;
    }

    /// Relee del disco el archivo de la pestaña `idx` del Inspector y actualiza
    /// `content`/`truncated`. Si la pestaña tenía diff, recalcula `after` y las
    /// estadísticas `added`/`removed` conservando `before`, `show_diff` y `split`.
    pub fn reload_inspector_tab(&mut self, idx: usize) -> Result<(), String> {
        let path = self
            .inspector_tabs
            .get(idx)
            .map(|tab| tab.path.clone())
            .ok_or_else(|| "pestaña del inspector inválida".to_string())?;
        let (content, truncated) = self.read_workspace_file(&path)?;
        let tab = self
            .inspector_tabs
            .get_mut(idx)
            .ok_or_else(|| "pestaña del inspector inválida".to_string())?;
        tab.content = Some(content.clone());
        tab.truncated = truncated;
        if let Some(diff) = tab.diff.as_mut() {
            let (added, removed) = crate::diff_util::diff_stats(&diff.before, &content);
            diff.after = content;
            diff.added = added;
            diff.removed = removed;
        }
        Ok(())
    }

    /// Revierte el archivo de la pestaña `idx` del Inspector a su estado previo:
    /// usa el `before` del diff si existe o, si no, el del último checkpoint de
    /// esa ruta. Escribe (o borra si no existía) de forma segura dentro del
    /// workspace, actualiza la pestaña y descarta los checkpoints de la ruta.
    pub fn revert_inspector_file(&mut self, idx: usize) -> Result<(), String> {
        let tab = self
            .inspector_tabs
            .get(idx)
            .ok_or_else(|| "pestaña del inspector inválida".to_string())?;
        let path = tab.path.clone();
        let last_cp = self
            .checkpoints
            .iter()
            .rev()
            .find(|cp| cp.path == path)
            .cloned();
        let (before, existed) = if let Some(diff) = &tab.diff {
            // El diff no guarda `existed`: lo tomamos del último checkpoint de
            // la misma ruta si lo hay; si no, asumimos que el archivo existía.
            let existed = last_cp.as_ref().map(|cp| cp.existed).unwrap_or(true);
            (diff.before.clone(), existed)
        } else if let Some(cp) = last_cp {
            (cp.before, cp.existed)
        } else {
            return Err(format!("No hay cambios que revertir para '{path}'"));
        };
        let abs = self
            .workspace_join_safe(&path)
            .ok_or_else(|| format!("ruta inválida: {path}"))?;
        if existed {
            if let Some(parent) = abs.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("crear carpeta de '{path}': {e}"))?;
            }
            std::fs::write(&abs, before.as_bytes())
                .map_err(|e| format!("escribir '{path}': {e}"))?;
        } else {
            match std::fs::remove_file(&abs) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("borrar '{path}': {e}")),
            }
        }
        if let Some(tab) = self.inspector_tabs.get_mut(idx) {
            tab.content = Some(before);
            tab.diff = None;
            tab.show_diff = false;
        }
        // El archivo vuelve al estado previo: los checkpoints de esa ruta ya no aplican.
        self.checkpoints.retain(|cp| cp.path != path);
        Ok(())
    }

    fn collapse_reasoning(&mut self, turn_id: u64) {
        if let Some(UiMessage::Assistant {
            reasoning_active,
            reasoning_open,
            think_started,
            think_secs,
            ..
        }) = self.last_assistant_mut(turn_id)
            && *reasoning_active
        {
            *reasoning_active = false;
            *reasoning_open = false;
            if let Some(t) = think_started.take() {
                *think_secs = t.elapsed().as_secs_f32();
            }
        }
    }

    fn push_think(&mut self, turn_id: u64, chunk: &str) {
        if let Some(UiMessage::Assistant {
            reasoning,
            reasoning_open,
            reasoning_active,
            think_started,
            ..
        }) = self.last_assistant_mut(turn_id)
        {
            if think_started.is_none() {
                *think_started = Some(Instant::now());
            }
            // Solo se abre automáticamente al empezar a pensar: si el usuario
            // lo colapsa mientras el modelo sigue razonando, se respeta.
            if !*reasoning_active {
                *reasoning_open = true;
            }
            *reasoning_active = true;
            reasoning.push_str(chunk);
        }
    }

    fn push_answer(&mut self, turn_id: u64, chunk: &str) {
        if chunk.is_empty() {
            return;
        }
        let collapse = if let Some(UiMessage::Assistant {
            text,
            reasoning_active,
            ..
        }) = self.last_assistant_mut(turn_id)
        {
            text.push_str(chunk);
            *reasoning_active
        } else {
            false
        };
        if collapse {
            self.collapse_reasoning(turn_id);
        }
    }

    const THINK_OPEN_TAG: &str = concat!("<", "think", ">");
    const THINK_CLOSE_TAG: &str = concat!("</", "think", ">");

    /// Vacía el texto retenido en la cola de etiquetas (fin de turno).
    fn flush_think_pending(&mut self, turn_id: u64) {
        if self.think_pending.is_empty() {
            return;
        }
        let rest = std::mem::take(&mut self.think_pending);
        if self.think_tag_open {
            self.push_think(turn_id, &rest);
        } else {
            self.push_answer(turn_id, &rest);
        }
    }

    fn push_text_with_think(&mut self, turn_id: u64, delta: &str) {
        self.think_pending.push_str(delta);
        loop {
            if self.think_tag_open {
                if let Some(pos) = self.think_pending.find(Self::THINK_CLOSE_TAG) {
                    let before = self.think_pending[..pos].to_string();
                    self.think_pending
                        .drain(..pos + Self::THINK_CLOSE_TAG.len());
                    self.push_think(turn_id, &before);
                    self.think_tag_open = false;
                    self.collapse_reasoning(turn_id);
                    continue;
                }
                // Retener solo un posible sufijo que sea prefijo de la etiqueta
                // de cierre (puede venir partido entre dos deltas).
                let keep = partial_tag_suffix_len(&self.think_pending, Self::THINK_CLOSE_TAG);
                let emit_len = self.think_pending.len() - keep;
                if emit_len > 0 {
                    let chunk = self.think_pending[..emit_len].to_string();
                    self.think_pending.drain(..emit_len);
                    self.push_think(turn_id, &chunk);
                }
                break;
            }
            if let Some(pos) = self.think_pending.find(Self::THINK_OPEN_TAG) {
                let before = self.think_pending[..pos].to_string();
                self.think_pending.drain(..pos + Self::THINK_OPEN_TAG.len());
                self.push_answer(turn_id, &before);
                self.think_tag_open = true;
                self.push_think(turn_id, "");
                continue;
            }
            let keep = partial_tag_suffix_len(&self.think_pending, Self::THINK_OPEN_TAG);
            let emit_len = self.think_pending.len() - keep;
            if emit_len > 0 {
                let chunk = self.think_pending[..emit_len].to_string();
                self.think_pending.drain(..emit_len);
                self.push_answer(turn_id, &chunk);
            }
            break;
        }
    }

    pub fn next_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    pub fn current_model(&self) -> Option<&ModelSpec> {
        self.models.iter().find(|m| m.id == self.model_id)
    }

    /// ¿Está activo el Modo Gratuito Comunitario (modelo local llama.cpp seleccionado)?
    pub fn local_free_active(&self) -> bool {
        self.current_model().is_some_and(ModelSpec::is_local)
    }

    pub fn current_model_label(&self) -> String {
        if let Some(model) = self.current_model() {
            return model.display.clone();
        }
        if self.model_id.trim().is_empty() {
            "Sin proveedor activo".to_string()
        } else {
            self.model_id.clone()
        }
    }

    /// ¿Se conoce la ventana de contexto del modelo? (`0` = desconocida).
    #[cfg(test)]
    pub fn context_window_known(&self) -> bool {
        self.telemetry.context_window > 0
    }

    /// Porcentaje de ventana usado (0..100). Si la ventana es desconocida
    /// (`context_window == 0`) devuelve `0.0` sin dividir ni estimar.
    pub fn context_percent(&self) -> f32 {
        let window = self.telemetry.context_window;
        if window == 0 {
            return 0.0;
        }
        let tokens = if self.telemetry.context_tokens > 0 {
            self.telemetry.context_tokens
        } else {
            self.context_breakdown.total_tokens
        };
        (tokens as f32 / window as f32 * 100.0).clamp(0.0, 100.0)
    }

    /// Porcentaje de acierto de caché (`cache_read_tokens / prompt_tokens`),
    /// si hay prompt tokens registrados.
    pub fn cache_hit_percent(&self) -> Option<f32> {
        if self.telemetry.prompt_tokens == 0 {
            return None;
        }
        Some(
            (self.telemetry.cache_read_tokens as f32 / self.telemetry.prompt_tokens as f32 * 100.0)
                .clamp(0.0, 100.0),
        )
    }

    pub fn saved_tokens(&self) -> u64 {
        self.telemetry
            .compression_saved_tokens
            .saturating_add(self.telemetry.prune_saved_tokens)
    }

    pub fn has_conversation(&self) -> bool {
        self.messages.iter().any(UiMessage::is_conversation)
    }

    pub fn push_user(&mut self, text: &str) {
        self.messages.push(UiMessage::User {
            text: text.to_string(),
        });
    }

    pub fn push_notice(&mut self, text: impl Into<String>, is_error: bool) {
        self.messages.push(UiMessage::Notice {
            text: text.into(),
            is_error,
        });
    }

    pub fn select_model_local(&mut self, model_id: &str) {
        if let Some(model) = self.models.iter().find(|m| m.id == model_id).cloned() {
            self.model_id = model.id.clone();
            // Adapta el razonamiento al vocabulario del modelo (Kitsune Power: On/Off).
            self.reasoning_effort = reasoning_effort_for_model(&model, &self.reasoning_effort);
            // La ventana puede ser 0 (desconocida) y se propaga tal cual.
            self.telemetry.context_window = model.context_window;
            self.context_breakdown.window_tokens = model.context_window;
            if self.has_active_tab() {
                let idx = self.active_tab;
                if let Some(tab) = self.tabs.get_mut(idx) {
                    tab.model_id = model.id.clone();
                }
            }
        }
        self.model_menu_open = false;
    }

    fn last_assistant_mut(&mut self, turn_id: u64) -> Option<&mut UiMessage> {
        self.messages
            .iter_mut()
            .rev()
            .find(|m| matches!(m, UiMessage::Assistant { turn_id: tid, .. } if *tid == turn_id))
    }

    fn finalize_running_assistant(&mut self) {
        for msg in self.messages.iter_mut().rev() {
            match msg {
                UiMessage::Assistant {
                    streaming, tools, ..
                } => {
                    *streaming = false;
                    for tool in tools.iter_mut() {
                        if tool.status == CardStatus::Running {
                            tool.status = CardStatus::Cancelled;
                            if tool.output.trim().is_empty() {
                                tool.output = "Ejecución interrumpida.".to_string();
                            }
                        }
                    }
                }
                UiMessage::User { .. } => break,
                _ => {}
            }
        }
    }

    fn finalize_reasoning_all(&mut self) {
        for msg in self.messages.iter_mut() {
            if let UiMessage::Assistant {
                reasoning_active,
                reasoning_open,
                think_started,
                think_secs,
                ..
            } = msg
                && *reasoning_active
            {
                *reasoning_active = false;
                *reasoning_open = false;
                if let Some(t) = think_started.take() {
                    *think_secs = t.elapsed().as_secs_f32();
                }
            }
        }
    }

    /// Aplica un evento del motor. Devuelve `true` si el número de mensajes cambió.
    pub fn apply_event(&mut self, event: AgentEvent) -> bool {
        let mut count_changed = false;
        match event {
            AgentEvent::TurnStarted => {
                self.busy = true;
                self.turns = self.turns.saturating_add(1);
                self.pending_approval = None;
                self.pending_question = None;
                self.last_stop = None;
                self.last_error = None;
            }
            AgentEvent::StepStarted { turn_id, iteration } => {
                let already = matches!(
                    self.messages.last(),
                    Some(UiMessage::Assistant { turn_id: tid, iteration: it, .. })
                        if *tid == turn_id && *it == iteration
                );
                if !already {
                    // Cerrar el streaming del paso anterior de este turno.
                    for msg in self.messages.iter_mut().rev() {
                        if let UiMessage::Assistant {
                            streaming, tools, ..
                        } = msg
                        {
                            *streaming = false;
                            for t in tools.iter_mut() {
                                if t.status == CardStatus::Running {
                                    t.status = CardStatus::Cancelled;
                                }
                            }
                        } else if !matches!(
                            msg,
                            UiMessage::Compaction { .. } | UiMessage::Notice { .. }
                        ) {
                            break;
                        }
                    }
                    let id = self.next_id();
                    self.think_tag_open = false;
                    self.think_pending.clear();
                    self.messages.push(UiMessage::Assistant {
                        id,
                        turn_id,
                        iteration,
                        reasoning: String::new(),
                        reasoning_open: false,
                        reasoning_active: false,
                        think_secs: 0.0,
                        think_started: None,
                        text: String::new(),
                        tools: Vec::new(),
                        streaming: true,
                        verified: None,
                        stop_label: None,
                        error: None,
                    });
                    count_changed = true;
                }
            }
            AgentEvent::ReasoningDelta { turn_id, delta } => {
                self.push_think(turn_id, &delta);
            }
            AgentEvent::TextDelta { turn_id, delta } => {
                self.push_text_with_think(turn_id, &delta);
            }
            AgentEvent::ToolStarted {
                turn_id,
                call_id,
                tool,
                cmd_preview,
                path,
            } => {
                if let Some(UiMessage::Assistant { tools, .. }) = self.last_assistant_mut(turn_id) {
                    tools.push(ToolCardView {
                        call_id,
                        tool,
                        cmd_preview,
                        status: CardStatus::Running,
                        duration_us: 0,
                        raw_bytes: 0,
                        compressed_bytes: 0,
                        tokens_before: 0,
                        tokens_after: 0,
                        saved_tokens: 0,
                        output: String::new(),
                        live_output: String::new(),
                        live_stderr: String::new(),
                        artifact: None,
                        diff: None,
                        file_path: path,
                        expanded: false,
                    });
                }
            }
            AgentEvent::ToolOutput {
                call_id,
                stream,
                delta,
            } => {
                if let Some(card) = find_tool_mut(&mut self.messages, &call_id) {
                    match stream {
                        crate::agent::events::OutputStream::Stdout => {
                            if card.live_output.len() < 40_000 {
                                card.live_output.push_str(&delta);
                            }
                        }
                        crate::agent::events::OutputStream::Stderr => {
                            if card.live_stderr.len() < 40_000 {
                                card.live_stderr.push_str(&delta);
                            }
                        }
                    }
                }
            }
            AgentEvent::ToolFinished {
                call_id,
                status,
                duration_us,
                raw_bytes,
                compressed_bytes,
                tokens_before,
                tokens_after,
                saved_tokens,
                output,
                artifact,
                diff,
                ..
            } => {
                if let Some(card) = find_tool_mut(&mut self.messages, &call_id) {
                    card.status = match status {
                        ToolStatus::Ok => CardStatus::Ok,
                        ToolStatus::Error => CardStatus::Error,
                        ToolStatus::Denied => CardStatus::Denied,
                        ToolStatus::Cancelled => CardStatus::Cancelled,
                    };
                    card.duration_us = duration_us;
                    card.raw_bytes = raw_bytes;
                    card.compressed_bytes = compressed_bytes;
                    card.tokens_before = tokens_before;
                    card.tokens_after = tokens_after;
                    card.saved_tokens = saved_tokens;
                    card.output = output;
                    card.artifact = artifact;
                    card.diff = diff;
                }
            }
            AgentEvent::ApprovalRequested { request } => {
                self.pending_approval = Some(request);
            }
            AgentEvent::ApprovalResolved { request_id } => {
                if self
                    .pending_approval
                    .as_ref()
                    .map(|r| r.id == request_id)
                    .unwrap_or(false)
                {
                    self.pending_approval = None;
                }
            }
            AgentEvent::QuestionRequested { request } => {
                self.pending_question = Some(request);
            }
            AgentEvent::QuestionResolved { request_id } => {
                if self
                    .pending_question
                    .as_ref()
                    .is_some_and(|q| q.id == request_id)
                {
                    self.pending_question = None;
                }
            }
            AgentEvent::Checkpoint {
                turn_id,
                path,
                existed,
                before,
            } => {
                self.register_checkpoint(Checkpoint {
                    turn_id,
                    path,
                    existed,
                    before,
                });
            }
            AgentEvent::SkillsLoaded { files } => {
                self.rule_files = files;
            }
            AgentEvent::McpStatus { servers } => {
                self.mcp_servers = servers;
            }
            AgentEvent::ProposalsUpdated { pending } => {
                // Estado global de la sesión: no se reinicia al limpiar/cambiar
                // de pestaña visible (las propuestas viven en disco).
                self.pending_proposals = pending;
            }
            AgentEvent::Compaction {
                before_tokens,
                after_tokens,
                summary,
            } => {
                // Cerrar streaming del último assistant si lo hay.
                for msg in self.messages.iter_mut().rev() {
                    if let UiMessage::Assistant { streaming, .. } = msg {
                        *streaming = false;
                        break;
                    }
                }
                let id = self.next_id();
                self.messages.push(UiMessage::Compaction {
                    id,
                    before: before_tokens,
                    after: after_tokens,
                    summary,
                    expanded: false,
                });
                // La compactación reduce los tokens de mensajes: el siguiente
                // evento `Usage`/`ContextUsage` del motor refresca el detalle.
                self.context_breakdown.messages_tokens = 0;
                self.context_breakdown.total_tokens = self
                    .context_breakdown
                    .used_total()
                    .saturating_add(self.context_breakdown.config_total());
                count_changed = true;
            }
            AgentEvent::Usage { telemetry } => {
                // Timeline de contexto: cuánto creció el contexto en este paso
                // respecto al anterior (si encogió, p. ej. por compactación, se
                // registra el contexto completo como añadido neto del paso).
                let previous = self.telemetry.context_tokens;
                let added = if telemetry.context_tokens >= previous {
                    telemetry.context_tokens.saturating_sub(previous)
                } else {
                    telemetry.context_tokens
                };
                self.context_steps.push(ContextStep {
                    context_tokens: telemetry.context_tokens,
                    added_tokens: added,
                    cost_usd: telemetry.session_cost_usd,
                });
                if self.context_steps.len() > MAX_CONTEXT_STEPS {
                    let drain = self.context_steps.len() - MAX_CONTEXT_STEPS;
                    self.context_steps.drain(0..drain);
                }
                // `context_window` puede venir 0 (desconocido): se guarda tal cual.
                self.telemetry = telemetry;
            }
            AgentEvent::ContextUsage { breakdown } => {
                self.context_breakdown = breakdown;
            }
            AgentEvent::CompactionDone => {
                self.busy = false;
                self.pending_approval = None;
                self.pending_question = None;
            }
            AgentEvent::TurnFinished {
                turn_id,
                stop_reason,
                verified,
                iterations,
                error,
            } => {
                self.busy = false;
                self.pending_approval = None;
                self.pending_question = None;
                self.last_stop = Some(stop_reason);
                self.last_iterations = iterations;
                self.last_error = error.clone();
                self.flush_think_pending(turn_id);
                self.finalize_running_assistant();
                self.finalize_reasoning_all();
                // Descartar pasos vacíos («paso N») al final del turno: el
                // badge final debe caer sobre la última respuesta con contenido.
                let mut dropped = false;
                loop {
                    let empty_shell = match self.messages.last() {
                        Some(UiMessage::Assistant {
                            turn_id: tid,
                            text,
                            reasoning,
                            tools,
                            error: err,
                            ..
                        }) => {
                            *tid == turn_id
                                && text.trim().is_empty()
                                && reasoning.trim().is_empty()
                                && tools.is_empty()
                                && err.is_none()
                        }
                        _ => false,
                    };
                    if !empty_shell {
                        break;
                    }
                    self.messages.pop();
                    dropped = true;
                }
                if dropped {
                    count_changed = true;
                }
                // Último asistente con contenido de este turno; si no hay,
                // el último asistente del turno (comportamiento previo).
                let target = self
                    .messages
                    .iter()
                    .rposition(|m| {
                        matches!(
                            m,
                            UiMessage::Assistant {
                                turn_id: tid,
                                text,
                                reasoning,
                                tools,
                                ..
                            } if *tid == turn_id
                                && (!text.trim().is_empty()
                                    || !reasoning.trim().is_empty()
                                    || !tools.is_empty())
                        )
                    })
                    .or_else(|| {
                        self.messages.iter().rposition(|m| {
                            matches!(m, UiMessage::Assistant { turn_id: tid, .. } if *tid == turn_id)
                        })
                    });
                let mut found = false;
                if let Some(idx) = target
                    && let Some(UiMessage::Assistant {
                        streaming,
                        verified: v,
                        stop_label,
                        error: err,
                        ..
                    }) = self.messages.get_mut(idx)
                {
                    *streaming = false;
                    *v = Some(verified);
                    *stop_label = Some(stop_reason.label().to_string());
                    if error.is_some() {
                        *err = error.clone();
                    }
                    found = true;
                }
                if !found {
                    let text = match &error {
                        Some(err) => format!("Turno terminado ({}): {err}", stop_reason.label()),
                        None => format!("Turno terminado: {}", stop_reason.label()),
                    };
                    self.push_notice(
                        text,
                        error.is_some() || stop_reason != StopReason::Completed,
                    );
                    count_changed = true;
                }
            }
            AgentEvent::Notice { text, is_error } => {
                self.push_notice(text, is_error);
                count_changed = true;
            }
            AgentEvent::LocalModelProgress {
                phase,
                bytes,
                total,
                message,
            } => {
                use crate::agent::events::LocalModelPhase;
                let previous = self.local_model_progress.as_ref().map(|p| p.phase);
                let now = std::time::Instant::now();
                let mut sample = self.local_model_progress.as_ref().and_then(|p| p.sample);
                let mut eta_secs = None;
                if phase == LocalModelPhase::Downloading && bytes > 0 && total > bytes {
                    match sample {
                        Some((at, sampled_bytes)) => {
                            let dt = now.duration_since(at).as_secs_f64();
                            let delta = bytes.saturating_sub(sampled_bytes);
                            if dt >= 0.2 && delta > 0 {
                                let speed = delta as f64 / dt;
                                eta_secs =
                                    Some(((total - bytes) as f64 / speed).ceil().max(1.0) as u64);
                                sample = Some((now, bytes));
                            }
                        }
                        None => sample = Some((now, bytes)),
                    }
                } else {
                    sample = None;
                }
                self.local_model_progress = Some(LocalModelProgressView {
                    phase,
                    bytes,
                    total,
                    message: message.clone(),
                    eta_secs,
                    sample,
                });
                if phase == LocalModelPhase::Ready
                    && previous.is_some_and(|p| p != LocalModelPhase::Ready)
                {
                    let label = crate::ai::local_engine::current_model_label();
                    if let Some(model) = self
                        .models
                        .iter_mut()
                        .find(|model| model.id == crate::agent::models::LOCAL_MODEL_ID)
                    {
                        model.display = label.clone();
                    }
                    self.push_notice(
                        format!(
                            "Kitsune Power listo: {label} instalado y cargado. Ya puedes usarlo sin API key."
                        ),
                        false,
                    );
                    count_changed = true;
                } else if phase == LocalModelPhase::Error
                    && previous != Some(LocalModelPhase::Error)
                {
                    let text = message.unwrap_or_else(|| {
                        "No se pudo instalar Kitsune Power (Kitsune 0.8B).".to_string()
                    });
                    self.push_notice(format!("Kitsune Power: {text}"), true);
                    count_changed = true;
                }
            }
            AgentEvent::WorkspaceChanged { path } => {
                // Cambiar de workspace conserva las pestañas/sesiones guardadas:
                // solo se resetea la vista visible a la bienvenida (sin pestaña
                // activa), limpiando contexto y pregunta pendiente.
                self.workspace = path;
                self.workspace_trusted = self.is_workspace_trusted();
                self.active_tab = self.tabs.len();
                self.reset_visible_session();
                self.pending_question = None;
                self.context_steps.clear();
                count_changed = true;
            }
        }
        count_changed
    }
}

/// Máximo de puntos en la serie temporal de contexto (`context_steps`).
const MAX_CONTEXT_STEPS: usize = 60;

/// Segundos epoch actuales (para `updated_at` de sesiones persistidas).
pub fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Avanza `next_id` para superar todos los ids numéricos de mensajes
/// (Assistant/Compaction) y de tool cards (`call_id` parseable como u64).
fn bump_next_id(next_id: &mut u64, messages: &[UiMessage]) {
    let mut seen = |id: u64| {
        if id >= *next_id {
            *next_id = id.saturating_add(1);
        }
    };
    for msg in messages {
        match msg {
            UiMessage::Assistant { id, tools, .. } => {
                seen(*id);
                for tool in tools {
                    if let Ok(numeric) = tool.call_id.trim().parse::<u64>() {
                        seen(numeric);
                    }
                }
            }
            UiMessage::Compaction { id, .. } => seen(*id),
            UiMessage::User { .. } | UiMessage::Notice { .. } => {}
        }
    }
}

/// Título de pestaña a partir del primer prompt (primera línea, máx. 28 chars).
pub fn session_title_from_prompt(text: &str) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("Nueva sesión");
    let collapsed = line.split_whitespace().collect::<Vec<_>>().join(" ");
    let clipped: String = collapsed.chars().take(28).collect();
    if clipped.is_empty() {
        "Nueva sesión".to_string()
    } else if collapsed.chars().count() > 28 {
        format!("{clipped}…")
    } else {
        clipped
    }
}

fn find_tool_mut<'a>(messages: &'a mut [UiMessage], call_id: &str) -> Option<&'a mut ToolCardView> {
    for msg in messages.iter_mut().rev() {
        if let UiMessage::Assistant { tools, .. } = msg
            && let Some(card) = tools.iter_mut().rev().find(|c| c.call_id == call_id)
        {
            return Some(card);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::events::{
        ContextBreakdown, ContextStep, DiffInfo, OutputStream, StopReason, UsageTelemetry,
    };
    use crate::agent::models::build_catalog;

    fn state() -> AppState {
        let mut s = AppState::new(
            PathBuf::from("."),
            build_catalog(),
            0,
            AutonomyMode::AutoApprove,
            "bgrep bfd bjq blood".into(),
        );
        s.ensure_active_tab();
        s
    }

    #[test]
    fn arranque_limpio_y_cierre_de_sesion_sin_crear_pestanas_infinitas() {
        let mut s = AppState::new(
            PathBuf::from("."),
            build_catalog(),
            0,
            AutonomyMode::AutoApprove,
            "bgrep bfd bjq blood".into(),
        );
        // La guía de configuración inicial arranca cerrada y sin completar.
        assert!(!s.onboarding_open);
        assert_eq!(s.onboarding_step, 0);
        assert!(!s.onboarding_completed);
        assert!(s.tabs.is_empty(), "arranque en bienvenida sin pestañas");
        assert!(!s.has_active_tab());
        assert!(!s.has_conversation());
        s.begin_prompt("  Arregla el bug de sesiones\ncon detalle");
        assert_eq!(s.tabs.len(), 1);
        assert_eq!(s.tabs[0].title, "Arregla el bug de sesiones");
        assert!(s.has_active_tab());
        // Simular cierre de la última pestaña: queda la bienvenida, sin crear otra.
        s.tabs.clear();
        s.active_tab = 0;
        s.reset_visible_session();
        assert!(s.tabs.is_empty());
        assert!(s.messages.is_empty());
        s.begin_prompt("Otro chat");
        assert_eq!(s.tabs.len(), 1);
        assert_eq!(s.tabs[0].title, "Otro chat");
    }

    #[test]
    fn bienvenida_limpia_al_cambiar_workspace_y_compactacion_libera_busy() {
        let mut s = state();
        // Avisos de bienvenida no ensucian la primera conversación.
        s.push_notice("aviso de bienvenida", false);
        s.begin_prompt("prompt nuevo");
        assert!(
            s.messages
                .iter()
                .all(|m| !matches!(m, UiMessage::Notice { .. })),
            "los avisos de bienvenida se limpian al abrir la conversación"
        );
        s.busy = true;
        s.apply_event(AgentEvent::CompactionDone);
        assert!(!s.busy);
        // Cambiar de workspace conserva las pestañas y vuelve a la bienvenida.
        s.snapshot_active_tab();
        s.busy = false;
        s.apply_event(AgentEvent::WorkspaceChanged {
            path: PathBuf::from("C:/otro"),
        });
        assert_eq!(s.tabs.len(), 1, "las sesiones guardadas se conservan");
        assert!(!s.has_active_tab(), "la vista visible queda en bienvenida");
        assert!(s.tabs[0].messages.iter().any(UiMessage::is_conversation));
        assert!(s.messages.is_empty());
        assert!(s.context_steps.is_empty());
        assert!(s.pending_question.is_none());
        assert_eq!(s.workspace, PathBuf::from("C:/otro"));
    }

    #[test]
    fn exporta_y_restaura_sesiones_como_pestanas_inactivas() {
        let mut s = state();
        s.begin_prompt("Arregla el bug de sesiones");
        s.apply_event(AgentEvent::TurnStarted);
        s.apply_event(AgentEvent::StepStarted {
            turn_id: 1,
            iteration: 1,
        });
        s.apply_event(AgentEvent::TextDelta {
            turn_id: 1,
            delta: "Hecho".into(),
        });
        s.apply_event(AgentEvent::TurnFinished {
            turn_id: 1,
            stop_reason: StopReason::Completed,
            verified: true,
            iterations: 1,
            error: None,
        });
        let exported = s.export_sessions();
        assert_eq!(exported.len(), 1);
        assert_eq!(exported[0].title, "Arregla el bug de sesiones");
        assert_eq!(
            exported[0].history,
            vec![(
                "Arregla el bug de sesiones".to_string(),
                "Hecho".to_string()
            )]
        );

        // Nuevo arranque: sesión restaurada inactiva + bienvenida limpia.
        let mut fresh = AppState::new(
            PathBuf::from("."),
            build_catalog(),
            0,
            AutonomyMode::AutoApprove,
            "bgrep bfd bjq blood".into(),
        );
        fresh.load_persisted_sessions(exported);
        assert_eq!(fresh.tabs.len(), 1);
        assert!(
            !fresh.has_active_tab(),
            "no se abre sola: queda la bienvenida"
        );
        assert!(fresh.messages.is_empty());
        assert_eq!(fresh.tabs[0].title, "Arregla el bug de sesiones");
        // Abrir la pestaña restaurada expone el historial.
        let _ = fresh.load_tab_snapshot(0);
        assert!(fresh.has_active_tab());
        assert_eq!(
            fresh.active_history(),
            vec![(
                "Arregla el bug de sesiones".to_string(),
                "Hecho".to_string()
            )]
        );
        // Un prompt nuevo crea su propia pestaña en lugar de reutilizar la guardada.
        let mut fresh2 = AppState::new(
            PathBuf::from("."),
            build_catalog(),
            0,
            AutonomyMode::AutoApprove,
            "bgrep bfd bjq blood".into(),
        );
        fresh2.load_persisted_sessions(fresh.export_sessions());
        fresh2.begin_prompt("Nueva tarea");
        assert_eq!(fresh2.tabs.len(), 2);
        assert_eq!(fresh2.tabs[1].title, "Nueva tarea");
        assert_eq!(fresh2.active_tab, 1);
    }

    #[test]
    fn titulo_de_sesion_se_recorta_a_28_chars() {
        let long = "a".repeat(40);
        let title = session_title_from_prompt(&long);
        assert!(title.ends_with('…'));
        assert!(title.chars().count() <= 29);
        assert_eq!(session_title_from_prompt("  "), "Nueva sesión");
    }

    #[test]
    fn aplica_streaming_y_tool_cards() {
        let mut s = state();
        s.push_user("hola");
        s.apply_event(AgentEvent::TurnStarted);
        s.apply_event(AgentEvent::StepStarted {
            turn_id: 1,
            iteration: 1,
        });
        s.apply_event(AgentEvent::ReasoningDelta {
            turn_id: 1,
            delta: "pensando".into(),
        });
        s.apply_event(AgentEvent::TextDelta {
            turn_id: 1,
            delta: "Hola ".into(),
        });
        s.apply_event(AgentEvent::ToolStarted {
            turn_id: 1,
            call_id: "c1".into(),
            tool: "blood_map".into(),
            cmd_preview: "blood map".into(),
            path: None,
        });
        s.apply_event(AgentEvent::ToolOutput {
            call_id: "c1".into(),
            stream: OutputStream::Stdout,
            delta: "linea\n".into(),
        });
        s.apply_event(AgentEvent::ToolFinished {
            call_id: "c1".into(),
            status: ToolStatus::Ok,
            duration_us: 5200,
            raw_bytes: 100,
            compressed_bytes: 50,
            tokens_before: 25,
            tokens_after: 12,
            saved_tokens: 13,
            output: "mapa".into(),
            artifact: None,
            diff: None,
        });
        s.apply_event(AgentEvent::TurnFinished {
            turn_id: 1,
            stop_reason: StopReason::Completed,
            verified: true,
            iterations: 1,
            error: None,
        });
        assert!(!s.busy);
        let assistant = s.messages.iter().find_map(|m| match m {
            UiMessage::Assistant {
                text,
                reasoning,
                tools,
                verified,
                ..
            } => Some((text.clone(), reasoning.clone(), tools.len(), *verified)),
            _ => None,
        });
        assert_eq!(
            assistant,
            Some(("Hola ".to_string(), "pensando".to_string(), 1, Some(true)))
        );
    }

    #[test]
    fn etiquetas_think_se_enrutan_al_razonamiento() {
        let mut s = state();
        s.apply_event(AgentEvent::TurnStarted);
        s.apply_event(AgentEvent::StepStarted {
            turn_id: 1,
            iteration: 1,
        });
        s.apply_event(AgentEvent::TextDelta {
            turn_id: 1,
            delta: "<think>analizo el ".into(),
        });
        s.apply_event(AgentEvent::TextDelta {
            turn_id: 1,
            delta: "problema</think>Respuesta final".into(),
        });
        let (reasoning, text, open) = s
            .messages
            .iter()
            .find_map(|m| match m {
                UiMessage::Assistant {
                    reasoning,
                    text,
                    reasoning_open,
                    ..
                } => Some((reasoning.clone(), text.clone(), *reasoning_open)),
                _ => None,
            })
            .expect("assistant");
        assert_eq!(reasoning, "analizo el problema");
        assert_eq!(text, "Respuesta final");
        assert!(!open, "el razonamiento se colapsa al empezar la respuesta");
    }

    #[test]
    fn etiquetas_think_partidas_entre_deltas_no_se_filtran_al_texto() {
        let open = concat!("<", "think", ">");
        let close = concat!("</", "think", ">");
        let mut s = state();
        s.apply_event(AgentEvent::TurnStarted);
        s.apply_event(AgentEvent::StepStarted {
            turn_id: 1,
            iteration: 1,
        });
        // La apertura llega partida en dos deltas y el cierre en otros dos.
        let open_mid = open.len() / 2;
        let close_mid = close.len() / 2;
        for delta in [
            format!("Hola {open}", open = &open[..open_mid]),
            format!("{}analizo el ", &open[open_mid..]),
            format!("problema{}", &close[..close_mid]),
            format!("{}Respuesta final", &close[close_mid..]),
        ] {
            s.apply_event(AgentEvent::TextDelta { turn_id: 1, delta });
        }
        s.apply_event(AgentEvent::TurnFinished {
            turn_id: 1,
            stop_reason: crate::agent::events::StopReason::Completed,
            verified: true,
            iterations: 1,
            error: None,
        });
        let (reasoning, text) = s
            .messages
            .iter()
            .find_map(|m| match m {
                UiMessage::Assistant {
                    reasoning, text, ..
                } => Some((reasoning.clone(), text.clone())),
                _ => None,
            })
            .expect("assistant");
        assert_eq!(text.trim(), "Hola Respuesta final");
        assert_eq!(reasoning, "analizo el problema");
        assert!(!text.contains("think"), "las etiquetas no deben verse");
    }

    #[test]
    fn esfuerzo_razonamiento_se_adapta_al_modelo() {
        let models = build_catalog();
        let local = models
            .iter()
            .find(|m| m.is_local())
            .expect("Kitsune Power en el catálogo");
        let external = models
            .iter()
            .find(|m| !m.is_local() && m.supports_reasoning())
            .or_else(|| models.iter().find(|m| !m.is_local()))
            .expect("modelo externo en el catálogo");
        // Kitsune Power: On/Off; cualquier nivel heredado equivale a On.
        assert_eq!(reasoning_effort_for_model(local, "auto"), "on");
        assert_eq!(reasoning_effort_for_model(local, "high"), "on");
        assert_eq!(reasoning_effort_for_model(local, "off"), "off");
        assert_eq!(reasoning_effort_for_model(local, "none"), "off");
        // Externo sin niveles publicados: también On/Off.
        let mut toggle_external = external.clone();
        toggle_external.reasoning = true;
        toggle_external.reasoning_efforts.clear();
        assert!(toggle_external.reasoning_is_toggle());
        assert_eq!(reasoning_effort_for_model(&toggle_external, "auto"), "on");
        assert_eq!(reasoning_effort_for_model(&toggle_external, "off"), "off");
        // Externo con niveles publicados: solo se elige un nivel soportado.
        let mut leveled = external.clone();
        leveled.reasoning = true;
        leveled.reasoning_efforts = vec!["low".into(), "high".into()];
        assert!(!leveled.reasoning_is_toggle());
        assert_eq!(reasoning_effort_for_model(&leveled, "low"), "low");
        assert_eq!(reasoning_effort_for_model(&leveled, "auto"), "high");
        assert_eq!(reasoning_effort_for_model(&leveled, "medium"), "high");
        assert_eq!(reasoning_effort_for_model(&leveled, "off"), "high");
        assert_eq!(reasoning_effort_for_model(&leveled, "max"), "high");
    }

    #[test]
    fn checkpoint_se_registra_y_cuenta_por_turno() {
        let dir = std::env::temp_dir().join(format!("kitsune-state-cp-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(dir.join("a.txt"), "nuevo\n");
        let mut s = AppState::new(
            dir.clone(),
            build_catalog(),
            0,
            AutonomyMode::AutoApprove,
            "bgrep bfd bjq blood".into(),
        );
        s.apply_event(AgentEvent::Checkpoint {
            turn_id: 3,
            path: "a.txt".into(),
            existed: true,
            before: "viejo\n".into(),
        });
        assert_eq!(s.checkpoints_for_turn(3), 1);
        assert!(s.inspector_open);
        let tab = s.inspector_tabs.first().expect("tab de inspector");
        assert_eq!(tab.path, "a.txt");
        let diff = tab.diff.as_ref().expect("diff");
        assert_eq!(diff.before, "viejo\n");
        assert_eq!(diff.after, "nuevo\n");
        assert!(tab.show_diff);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn historial_empareja_turnos_para_restaurar_pestanas() {
        let mut s = state();
        s.push_user("hola");
        s.apply_event(AgentEvent::TurnStarted);
        s.apply_event(AgentEvent::StepStarted {
            turn_id: 1,
            iteration: 1,
        });
        s.apply_event(AgentEvent::TextDelta {
            turn_id: 1,
            delta: "respuesta".into(),
        });
        s.apply_event(AgentEvent::TurnFinished {
            turn_id: 1,
            stop_reason: StopReason::Completed,
            verified: true,
            iterations: 1,
            error: None,
        });
        assert_eq!(
            AppState::history_from_messages(&s.messages),
            vec![("hola".to_string(), "respuesta".to_string())]
        );
        // Snapshot + restauración de pestaña conserva los mensajes.
        s.snapshot_active_tab();
        let idx = s.push_empty_tab();
        let _ = s.load_tab_snapshot(idx);
        assert!(s.messages.is_empty());
        let _ = s.load_tab_snapshot(0);
        assert_eq!(s.active_tab, 0);
        assert_eq!(
            AppState::history_from_messages(&s.messages),
            vec![("hola".to_string(), "respuesta".to_string())]
        );
        assert_eq!(s.tabs.len(), 2);
        let _ = idx;
    }

    /// Spec sintético con `key_env` inexistente para no depender del entorno real.
    fn synth_model(id: &str, display: &str, provider: &str, key_env: &'static str) -> ModelSpec {
        ModelSpec {
            id: id.to_string(),
            display: display.to_string(),
            provider_label: provider.to_string(),
            kind: crate::agent::models::ProviderKind::OpenAiCompatible,
            key_env,
            base_url_env: "KITSUNE_TEST_NO_EXISTE_URL",
            default_base_url: "https://example.invalid/v1".to_string(),
            context_window: 64_000,
            max_output: 4_096,
            input_per_m: 0.0,
            output_per_m: 0.0,
            cache_read_mult: 0.0,
            cache_write_mult: 0.0,
            reasoning: false,
            vision: false,
            video: false,
            tool_call: true,
            reasoning_efforts: Vec::new(),
        }
    }

    fn synth_cred(env: &str, label: &str, key: &str) -> ProviderCredential {
        ProviderCredential {
            env: env.to_string(),
            label: label.to_string(),
            key: key.to_string(),
            base_url: String::new(),
        }
    }

    fn synth_state(models: Vec<ModelSpec>, creds: Vec<ProviderCredential>) -> AppState {
        let mut s = AppState::new(
            PathBuf::from("."),
            models,
            0,
            AutonomyMode::AutoApprove,
            String::new(),
        );
        s.provider_keys = creds;
        s.api_key_override.clear();
        s
    }

    #[test]
    fn model_groups_filtered_solo_activos_y_filtra_por_texto() {
        let models = vec![
            synth_model(
                "alpha-mini",
                "Alpha Mini",
                "Proveedor A",
                "KITSUNE_TEST_NO_EXISTE_A",
            ),
            synth_model(
                "alpha-pro",
                "Alpha Pro",
                "Proveedor A",
                "KITSUNE_TEST_NO_EXISTE_A",
            ),
            synth_model(
                "beta-chat",
                "Beta Chat",
                "Proveedor B",
                "KITSUNE_TEST_NO_EXISTE_B",
            ),
            synth_model(
                "gamma-x",
                "Gamma X",
                "Proveedor C",
                "KITSUNE_TEST_NO_EXISTE_C",
            ),
        ];
        let creds = vec![
            synth_cred("KITSUNE_TEST_NO_EXISTE_A", "Proveedor A", "sk-test-a"),
            synth_cred("KITSUNE_TEST_NO_EXISTE_B", "Proveedor B", "sk-test-b"),
            synth_cred("KITSUNE_TEST_NO_EXISTE_C", "Proveedor C", "   "),
        ];
        let s = synth_state(models, creds);

        // Solo aparecen proveedores con credencial de sesión no vacía.
        let groups = s.model_groups();
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].0, "Proveedor A");
        assert_eq!(
            groups[0]
                .1
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>(),
            vec!["alpha-mini", "alpha-pro"]
        );
        assert_eq!(groups[1].0, "Proveedor B");
        assert_eq!(
            groups[1]
                .1
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>(),
            vec!["beta-chat"]
        );
        assert_eq!(s.active_model_count(), 3);

        // Filtro por texto (sin distinguir mayúsculas).
        let filtered = s.model_groups_filtered("ALPHA-PRO");
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].0, "Proveedor A");
        assert_eq!(
            filtered[0]
                .1
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>(),
            vec!["alpha-pro"]
        );

        // Un proveedor inactivo nunca aparece aunque coincida con la consulta.
        assert!(s.model_groups_filtered("gamma").is_empty());

        // El filtro por proveedor conserva solo los modelos activos que coinciden.
        let by_provider = s.model_groups_filtered("proveedor b");
        assert_eq!(by_provider.len(), 1);
        assert_eq!(by_provider[0].1.len(), 1);
        assert_eq!(by_provider[0].1[0].id, "beta-chat");
    }

    /// Catálogo sintético para pruebas de visibilidad: A y B tienen credencial
    /// de sesión (3 modelos visibles) y C no (inactivo).
    fn visibility_fixture() -> AppState {
        let models = vec![
            synth_model(
                "alpha-uno",
                "Alpha Uno",
                "Proveedor A",
                "KITSUNE_TEST_NO_EXISTE_A",
            ),
            synth_model(
                "alpha-dos",
                "Alpha Dos",
                "Proveedor A",
                "KITSUNE_TEST_NO_EXISTE_A",
            ),
            synth_model(
                "beta-uno",
                "Beta Uno",
                "Proveedor B",
                "KITSUNE_TEST_NO_EXISTE_B",
            ),
            synth_model(
                "gamma-uno",
                "Gamma Uno",
                "Proveedor C",
                "KITSUNE_TEST_NO_EXISTE_C",
            ),
        ];
        let creds = vec![
            synth_cred("KITSUNE_TEST_NO_EXISTE_A", "Proveedor A", "sk-test-a"),
            synth_cred("KITSUNE_TEST_NO_EXISTE_B", "Proveedor B", "sk-test-b"),
            synth_cred("KITSUNE_TEST_NO_EXISTE_C", "Proveedor C", "   "),
        ];
        synth_state(models, creds)
    }

    #[test]
    fn proveedor_deshabilitado_oculta_modelos_y_se_puede_reactivar() {
        let mut s = visibility_fixture();
        let alpha = s.models[0].clone();
        s.select_model_local("alpha-uno");
        assert!(s.model_has_key(&alpha));

        s.set_provider_disabled("kitsune_test_no_existe_a", "", true);
        assert_eq!(
            s.disabled_providers,
            vec!["kitsune_test_no_existe_a".to_string()]
        );
        assert!(s.provider_is_disabled("KITSUNE_TEST_NO_EXISTE_A", "Proveedor A"));
        assert!(!s.provider_is_disabled("KITSUNE_NO_EXISTE_X", "Otro"));
        assert!(!s.model_has_key(&alpha));
        assert_eq!(s.visible_model_count(), 1);
        assert_eq!(s.model_id, "beta-uno");
        assert!(
            s.engine_models()
                .iter()
                .all(|m| m.provider_label != "Proveedor A")
        );

        // Desactivar por etiqueta (sin distinguir mayúsculas).
        s.set_provider_disabled("", "proveedor b", true);
        assert_eq!(s.visible_model_count(), 0);
        assert_eq!(s.model_id, "");
        assert!(!s.current_model_is_active());

        // Reactivar elimina las entradas que coinciden por env o etiqueta.
        s.set_provider_disabled("kitsune_test_no_existe_a", "Proveedor A", false);
        assert_eq!(s.disabled_providers, vec!["proveedor b".to_string()]);
        assert_eq!(s.visible_model_count(), 2);
        assert_eq!(s.model_id, "alpha-uno");
        s.set_provider_disabled("KITSUNE_TEST_NO_EXISTE_B", "PROVEEDOR B", false);
        assert!(s.disabled_providers.is_empty());
        assert_eq!(s.visible_model_count(), 3);

        // Desactivar dos veces no duplica entradas.
        s.set_provider_disabled("KITSUNE_TEST_NO_EXISTE_A", "Proveedor A", true);
        s.set_provider_disabled("kitsune_test_no_existe_a", "Proveedor A", true);
        assert_eq!(s.disabled_providers.len(), 1);
    }

    #[test]
    fn model_groups_oculta_deshabilitados_y_all_active_los_incluye() {
        let mut s = visibility_fixture();
        assert_eq!(s.visible_model_count(), 3);
        assert_eq!(s.set_model_visible("alpha-dos", false), Ok(()));
        assert!(s.model_is_disabled("alpha-dos"));
        assert_eq!(s.visible_model_count(), 2);

        // El selector (Composer / Roles) excluye los ocultos.
        let groups = s.model_groups();
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].0, "Proveedor A");
        assert_eq!(
            groups[0]
                .1
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>(),
            vec!["alpha-uno"]
        );
        assert_eq!(
            groups[1]
                .1
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>(),
            vec!["beta-uno"]
        );
        let filtered = s.model_groups_filtered("alpha");
        assert_eq!(filtered.len(), 1);
        assert_eq!(
            filtered[0]
                .1
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>(),
            vec!["alpha-uno"]
        );
        assert!(s.model_groups_filtered("alpha-dos").is_empty());

        // Ajustes → Modelos incluye también los ocultos, agrupados igual.
        let all = s.all_active_model_groups_filtered("");
        assert_eq!(all.len(), 2);
        assert_eq!(
            all[0].1.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["alpha-uno", "alpha-dos"]
        );
        let hidden_match = s.all_active_model_groups_filtered("alpha-dos");
        assert_eq!(hidden_match.len(), 1);
        assert_eq!(hidden_match[0].0, "Proveedor A");
        assert_eq!(
            hidden_match[0]
                .1
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>(),
            vec!["alpha-dos"]
        );
        // Un proveedor inactivo sigue fuera aunque la consulta coincida.
        assert!(s.all_active_model_groups_filtered("gamma").is_empty());
    }

    #[test]
    fn set_model_visible_false_del_actual_salta_a_otro_visible() {
        let mut s = visibility_fixture();
        s.models[0].context_window = 128_000;
        s.models[2].context_window = 200_000;
        s.select_model_local("alpha-uno");
        assert_eq!(s.model_id, "alpha-uno");

        assert_eq!(s.set_model_visible("alpha-uno", false), Ok(()));
        assert!(s.model_is_disabled("alpha-uno"));
        assert_eq!(s.disabled_models, vec!["alpha-uno".to_string()]);
        // El modelo actual oculto salta al primer modelo visible.
        assert_eq!(s.model_id, "alpha-dos");
        assert_eq!(s.telemetry.context_window, 64_000);
        assert_eq!(s.context_breakdown.window_tokens, 64_000);
        assert!(s.current_model_is_active());

        // Ocultar de nuevo un modelo ya oculto es idempotente.
        assert_eq!(s.set_model_visible("alpha-uno", false), Ok(()));
        assert_eq!(s.disabled_models.len(), 1);

        // Volver a mostrarlo lo quita de disabled_models sin tocar la selección.
        assert_eq!(s.set_model_visible("alpha-uno", true), Ok(()));
        assert!(!s.model_is_disabled("alpha-uno"));
        assert!(s.disabled_models.is_empty());
        assert_eq!(s.model_id, "alpha-dos");
        // Mostrar un id inexistente no altera el estado.
        assert_eq!(s.set_model_visible("fantasma", true), Ok(()));
        assert!(s.disabled_models.is_empty());
    }

    #[test]
    fn set_model_visible_no_permite_ocultar_el_ultimo_visible() {
        let models = vec![synth_model(
            "solo-activo",
            "Solo Activo",
            "Proveedor A",
            "KITSUNE_TEST_NO_EXISTE_A",
        )];
        let creds = vec![synth_cred(
            "KITSUNE_TEST_NO_EXISTE_A",
            "Proveedor A",
            "sk-test-a",
        )];
        let mut s = synth_state(models, creds);
        assert_eq!(s.visible_model_count(), 1);
        assert!(s.set_model_visible("solo-activo", false).is_err());
        assert!(s.disabled_models.is_empty());
        assert_eq!(s.model_id, "solo-activo");
        assert_eq!(s.visible_model_count(), 1);
        // Un modelo desconocido devuelve error sin modificar el estado.
        assert!(s.set_model_visible("fantasma", false).is_err());
        assert!(s.disabled_models.is_empty());

        // Con varios visibles se pueden ocultar hasta que quede el último.
        let mut multi = visibility_fixture();
        assert_eq!(multi.set_model_visible("alpha-dos", false), Ok(()));
        assert_eq!(multi.set_model_visible("beta-uno", false), Ok(()));
        assert_eq!(multi.visible_model_count(), 1);
        let err = multi
            .set_model_visible("alpha-uno", false)
            .expect_err("no debe ocultar el último visible");
        assert!(err.contains("al menos un modelo visible"));
        assert!(!multi.model_is_disabled("alpha-uno"));
        assert_eq!(multi.visible_model_count(), 1);
        assert_eq!(multi.model_id, "alpha-uno");
    }

    #[test]
    fn engine_models_solo_devuelve_visibles() {
        let mut s = visibility_fixture();
        assert_eq!(
            s.engine_models()
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>(),
            vec!["alpha-uno", "alpha-dos", "beta-uno"]
        );
        assert_eq!(s.set_model_visible("alpha-dos", false), Ok(()));
        assert_eq!(s.set_model_visible("beta-uno", false), Ok(()));
        assert_eq!(
            s.engine_models()
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>(),
            vec!["alpha-uno"]
        );
        // El modelo inactivo (gamma) nunca se envía al motor.
        assert!(!s.engine_models().iter().any(|m| m.id == "gamma-uno"));
        // Sin credenciales no hay visibles y la lista queda vacía.
        for cred in s.provider_keys.iter_mut() {
            cred.key.clear();
        }
        assert!(s.engine_models().is_empty());
    }

    #[test]
    fn pick_best_model_prefiere_herramientas_razonamiento_vision_y_tamano() {
        let mut nano = synth_model(
            "nvidia/nemotron-3.5-nano-30b",
            "Nano 30B",
            "NVIDIA",
            "KITSUNE_TEST_NO_EXISTE_X",
        );
        nano.tool_call = true;
        nano.reasoning = true;
        nano.context_window = 1_000_000;
        let mut super_vl = synth_model(
            "nvidia/nemotron-3.5-super-vl-120b-a12b",
            "Super VL 120B",
            "NVIDIA",
            "KITSUNE_TEST_NO_EXISTE_X",
        );
        super_vl.tool_call = true;
        super_vl.reasoning = true;
        super_vl.vision = true;
        super_vl.context_window = 1_048_576;
        let mut lightning = synth_model(
            "nemotron-3.5-lightning-30b",
            "Lightning",
            "NVIDIA",
            "KITSUNE_TEST_NO_EXISTE_X",
        );
        lightning.tool_call = true;
        lightning.reasoning = true;
        lightning.context_window = 1_048_576;
        let mut no_tools = synth_model(
            "super-120b",
            "Super 120B",
            "NVIDIA",
            "KITSUNE_TEST_NO_EXISTE_X",
        );
        no_tools.tool_call = false;
        no_tools.reasoning = true;
        no_tools.context_window = 2_000_000;
        let models = vec![lightning, super_vl.clone(), nano, no_tools];
        let best = AppState::pick_best_model(&models).expect("debe haber mejor modelo");
        assert_eq!(best.id, super_vl.id);
        assert!(AppState::pick_best_model(&[]).is_none());
    }

    #[test]
    fn campos_de_prueba_de_modelos_efimeros_y_por_defecto() {
        let s = state();
        assert!(!s.model_probe_running);
        assert_eq!(s.model_probe_total, 0);
        assert_eq!(s.model_probe_done, 0);
        assert_eq!(s.model_probe_ok, 0);
        assert_eq!(s.model_probe_hidden, 0);
        assert!(s.model_probe_error.is_none());
        assert!(!s.onboarding_probe_started);
    }

    #[test]
    fn esfuerzo_razonamiento_por_defecto_y_normalizacion() {
        let s = state();
        assert_eq!(s.reasoning_effort, "auto");
        assert_eq!(s.reasoning_effort, DEFAULT_REASONING_EFFORT);
        for valid in [
            "auto", "on", "off", "low", "medium", "high", "max", "minimal", "xhigh", "none",
        ] {
            assert_eq!(normalize_reasoning_effort(valid), valid);
            assert_eq!(
                normalize_reasoning_effort(&valid.to_ascii_uppercase()),
                valid
            );
        }
        assert_eq!(normalize_reasoning_effort("  HIGH  "), "high");
        assert_eq!(normalize_reasoning_effort(""), "auto");
        assert_eq!(normalize_reasoning_effort("   "), "auto");
        assert_eq!(normalize_reasoning_effort("ultra"), "auto");
        assert_eq!(normalize_reasoning_effort("medium-high"), "auto");
        assert_eq!(reasoning_effort_label("auto"), "Auto");
        assert_eq!(reasoning_effort_label("on"), "On");
        assert_eq!(reasoning_effort_label("off"), "Off");
        assert_eq!(reasoning_effort_label("xhigh"), "XHigh");
        assert_eq!(reasoning_effort_label("medium"), "Medium");
        assert_eq!(reasoning_effort_label("desconocido"), "Auto");
    }

    #[test]
    fn adjuntos_y_modelos_de_prueba_arrancan_vacios() {
        let mut s = state();
        assert!(s.pending_attachments.is_empty());
        assert!(s.model_probe_working.is_empty());
        s.model_probe_working = vec!["alpha-uno".into(), "beta-uno".into()];
        assert_eq!(s.model_probe_working.len(), 2);
        s.pending_attachments.clear();
        assert!(s.pending_attachments.is_empty());
    }

    #[test]
    fn hide_failed_probe_models_oculta_fallidos_y_conserva_uno_visible() {
        let mut s = visibility_fixture();
        s.select_model_local("alpha-uno");
        assert_eq!(s.visible_model_count(), 3);

        // Fallan el modelo activo y uno de otro proveedor: se ocultan ambos y la
        // selección salta al único visible restante.
        let failed = vec!["alpha-uno".to_string(), "beta-uno".to_string()];
        assert_eq!(s.hide_failed_probe_models(&failed), 2);
        assert!(s.model_is_disabled("alpha-uno"));
        assert!(s.model_is_disabled("beta-uno"));
        assert!(!s.model_is_disabled("alpha-dos"));
        assert_eq!(s.visible_model_count(), 1);
        assert_eq!(s.model_id, "alpha-dos");

        // Si fallan todos los visibles no se oculta ninguno (no se vacía el selector).
        let mut all = visibility_fixture();
        let all_failed = vec![
            "alpha-uno".to_string(),
            "alpha-dos".to_string(),
            "beta-uno".to_string(),
        ];
        assert_eq!(all.hide_failed_probe_models(&all_failed), 0);
        assert!(all.disabled_models.is_empty());
        assert_eq!(all.visible_model_count(), 3);
        assert_eq!(all.model_id, "alpha-uno");

        // Ids desconocidos, duplicados o ya ocultos se ignoran.
        let mut s2 = visibility_fixture();
        assert_eq!(s2.set_model_visible("beta-uno", false), Ok(()));
        let failed = vec![
            "fantasma".to_string(),
            "beta-uno".to_string(),
            "alpha-dos".to_string(),
            "alpha-dos".to_string(),
        ];
        assert_eq!(s2.hide_failed_probe_models(&failed), 1);
        assert!(s2.model_is_disabled("alpha-dos"));
        assert_eq!(s2.visible_model_count(), 1);
        assert_eq!(s2.model_id, "alpha-uno");
    }

    #[test]
    fn keep_model_selection_valid_evita_modelo_deshabilitado() {
        let mut s = visibility_fixture();
        s.models[0].context_window = 111_000;
        s.models[2].context_window = 222_000;
        s.select_model_local("alpha-uno");
        // Estado equivalente a aplicar preferencias con el modelo actual oculto.
        s.disabled_models.push("alpha-uno".to_string());
        s.keep_model_selection_valid();
        assert_ne!(s.model_id, "alpha-uno");
        assert_eq!(s.model_id, "alpha-dos");
        assert_eq!(s.telemetry.context_window, 64_000);
        assert_eq!(s.context_breakdown.window_tokens, 64_000);

        // Si el único visible es beta-uno, el fallback lo elige.
        s.disabled_models = vec!["alpha-uno".to_string(), "alpha-dos".to_string()];
        s.model_id = "alpha-uno".to_string();
        s.keep_model_selection_valid();
        assert_eq!(s.model_id, "beta-uno");
        assert_eq!(s.telemetry.context_window, 222_000);
        assert_eq!(s.context_breakdown.window_tokens, 222_000);
        assert!(s.current_model_is_active());

        // Sin ningún visible se limpia la selección (no conserva un oculto) y
        // la ventana pasa a desconocida (0).
        s.disabled_models.push("beta-uno".to_string());
        s.model_id = "alpha-dos".to_string();
        s.keep_model_selection_valid();
        assert_eq!(s.model_id, "");
        assert_eq!(s.telemetry.context_window, 0);
        assert_eq!(s.context_breakdown.window_tokens, 0);
        assert!(s.current_model().is_none());
        assert!(!s.current_model_is_active());

        // Si el actual ya no está en catálogo y no hay visibles, también se
        // limpia aunque existan modelos activos ocultos.
        s.model_id = "desaparecido".to_string();
        s.keep_model_selection_valid();
        assert_eq!(s.model_id, "");
        assert_eq!(s.telemetry.context_window, 0);
        assert_eq!(s.context_breakdown.window_tokens, 0);
    }

    #[test]
    fn set_model_visible_permite_ocultar_modelo_no_visible() {
        let mut s = visibility_fixture();
        // gamma-uno tiene proveedor inactivo: no es visible ni cuenta como último.
        let gamma = s
            .models
            .iter()
            .find(|m| m.id == "gamma-uno")
            .cloned()
            .expect("modelo gamma");
        assert!(!s.model_is_visible(&gamma));
        assert_eq!(s.set_model_visible("gamma-uno", false), Ok(()));
        assert!(s.model_is_disabled("gamma-uno"));
        assert_eq!(s.visible_model_count(), 3);

        // Contraste: ocultar los visibles hasta el último sigue bloqueado.
        assert_eq!(s.set_model_visible("alpha-dos", false), Ok(()));
        assert_eq!(s.set_model_visible("beta-uno", false), Ok(()));
        assert!(s.set_model_visible("alpha-uno", false).is_err());
        assert_eq!(s.visible_model_count(), 1);
        // Volver a mostrarlo lo quita de ocultos (aunque siga inactivo).
        assert_eq!(s.set_model_visible("gamma-uno", true), Ok(()));
        assert!(!s.model_is_disabled("gamma-uno"));

        // Con un único modelo en catálogo y proveedor inactivo (0 visibles),
        // ocultarlo no debe fallar por "último modelo visible".
        let models = vec![synth_model(
            "inactivo",
            "Inactivo",
            "Proveedor C",
            "KITSUNE_TEST_NO_EXISTE_C",
        )];
        let creds = vec![synth_cred("KITSUNE_TEST_NO_EXISTE_C", "Proveedor C", "   ")];
        let mut solo = synth_state(models, creds);
        assert_eq!(solo.visible_model_count(), 0);
        assert_eq!(solo.set_model_visible("inactivo", false), Ok(()));
        assert!(solo.model_is_disabled("inactivo"));
    }

    #[test]
    fn keep_model_selection_valid_selecciona_preferred_model_cuando_aparece() {
        let mut s = visibility_fixture();
        s.preferred_model = Some("nuevo-modelo".into());
        let baseline = s.model_id.clone();
        s.keep_model_selection_valid();
        assert_eq!(
            s.model_id, baseline,
            "sin el modelo aún se conserva el actual"
        );
        assert_eq!(s.preferred_model.as_deref(), Some("nuevo-modelo"));

        let mut discovered = s.models[0].clone();
        discovered.id = "nuevo-modelo".into();
        discovered.context_window = 123_456;
        s.models.push(discovered);
        s.keep_model_selection_valid();
        assert_eq!(s.model_id, "nuevo-modelo");
        assert_eq!(s.telemetry.context_window, 123_456);
        assert_eq!(s.context_breakdown.window_tokens, 123_456);
        assert!(s.preferred_model.is_none());
    }

    #[test]
    fn pestana_con_modelo_oculto_cae_al_modelo_global_visible() {
        let models = vec![
            synth_model("alpha", "Alpha", "Proveedor A", "KITSUNE_TEST_NO_EXISTE_A"),
            synth_model("beta", "Beta", "Proveedor B", "KITSUNE_TEST_NO_EXISTE_B"),
        ];
        let creds = vec![
            synth_cred("KITSUNE_TEST_NO_EXISTE_A", "Proveedor A", "sk-a"),
            synth_cred("KITSUNE_TEST_NO_EXISTE_B", "Proveedor B", "sk-b"),
        ];
        let mut s = synth_state(models.clone(), creds.clone());
        assert_eq!(s.model_id, "alpha");

        // Cargar sesión persistida con un modelo que ha quedado oculto.
        s.disabled_models = vec!["beta".to_string()];
        let persisted = crate::session_store::PersistedSession {
            title: "Sesión beta".into(),
            history: vec![("hola".into(), "respuesta".into())],
            model_id: "beta".into(),
            ..Default::default()
        };
        s.load_persisted_sessions(vec![persisted]);
        assert_eq!(s.tabs.len(), 1);
        assert_eq!(
            s.tabs[0].model_id, "alpha",
            "un modelo oculto no se restaura como modelo de pestaña"
        );

        // Restaurar snapshot de una pestaña cuyo modelo quedó oculto no cambia
        // el modelo global actual.
        let mut s2 = synth_state(models, creds);
        s2.begin_prompt("hola");
        s2.select_model_local("beta");
        s2.snapshot_active_tab();
        s2.select_model_local("alpha");
        s2.disabled_models = vec!["beta".to_string()];
        assert_eq!(s2.load_tab_snapshot(0), None);
        assert_eq!(s2.model_id, "alpha");
    }

    #[test]
    fn keep_model_selection_valid_salta_a_modelo_activo() {
        let models = vec![
            synth_model(
                "inactivo",
                "Inactivo",
                "Proveedor A",
                "KITSUNE_TEST_NO_EXISTE_A",
            ),
            synth_model(
                "activo",
                "Activo",
                "Proveedor B",
                "KITSUNE_TEST_NO_EXISTE_B",
            ),
        ];
        let creds = vec![
            synth_cred("KITSUNE_TEST_NO_EXISTE_A", "Proveedor A", ""),
            synth_cred("KITSUNE_TEST_NO_EXISTE_B", "Proveedor B", "sk-test-b"),
        ];
        let mut s = synth_state(models, creds);
        assert_eq!(s.model_id, "inactivo");
        assert!(!s.current_model_is_active());
        s.telemetry.context_window = 1;

        // El actual no está activo → pasa al primer modelo activo.
        s.keep_model_selection_valid();
        assert_eq!(s.model_id, "activo");
        assert_eq!(s.telemetry.context_window, 64_000);
        assert!(s.current_model_is_active());

        // Sin ningún modelo visible se limpia la selección (no conserva un
        // modelo de proveedor inactivo).
        if let Some(cred) = s.provider_keys.get_mut(1) {
            cred.key.clear();
        }
        assert!(!s.has_active_model());
        s.keep_model_selection_valid();
        assert_eq!(s.model_id, "");
        assert_eq!(s.telemetry.context_window, 0);
        assert!(!s.current_model_is_active());

        // Si el actual ya no está en catálogo y no hay visibles, sigue vacío.
        s.model_id = "desaparecido".to_string();
        s.keep_model_selection_valid();
        assert_eq!(s.model_id, "");
        assert_eq!(s.telemetry.context_window, 0);
    }

    #[test]
    fn sin_credenciales_no_hay_modelo_activo() {
        let models = vec![
            synth_model("m1", "Uno", "Proveedor A", "KITSUNE_TEST_NO_EXISTE_A"),
            synth_model("m2", "Dos", "Proveedor B", "KITSUNE_TEST_NO_EXISTE_B"),
        ];
        let creds = vec![
            synth_cred("KITSUNE_TEST_NO_EXISTE_A", "Proveedor A", ""),
            synth_cred("KITSUNE_TEST_NO_EXISTE_B", "Proveedor B", "  "),
        ];
        let s = synth_state(models, creds);
        assert!(!s.has_active_model());
        assert_eq!(s.active_model_count(), 0);
        assert!(!s.current_model_is_active());
        assert!(s.model_groups().is_empty());
        assert!(s.model_groups_filtered("uno").is_empty());
        assert!(s.auto_subagent_model().is_none());
        assert!(s.auto_subagent_preview(SubagentProfile::Smart).is_none());
    }

    #[test]
    fn catalogo_vacio_arranca_sin_modelo_activo() {
        let mut s = AppState::new(
            PathBuf::from("."),
            Vec::new(),
            0,
            AutonomyMode::AutoApprove,
            String::new(),
        );
        assert!(s.models.is_empty());
        assert_eq!(s.model_id, "");
        assert_eq!(s.telemetry.context_window, 0);
        assert_eq!(s.context_breakdown.window_tokens, 0);
        assert!(s.current_model().is_none());
        assert!(!s.current_model_is_active());
        assert_eq!(s.current_model_label(), "Sin proveedor activo");
        assert!(s.model_groups().is_empty());
        // Estabilizar sin catálogo mantiene la selección vacía.
        s.keep_model_selection_valid();
        assert_eq!(s.model_id, "");
        assert_eq!(s.telemetry.context_window, 0);
    }

    #[test]
    fn discovery_exitoso_agrega_y_selecciona_modelos_visibles() {
        let mut s = synth_state(
            Vec::new(),
            vec![synth_cred(
                "KITSUNE_TEST_NO_EXISTE_A",
                "Proveedor A",
                "sk-a",
            )],
        );
        assert_eq!(s.model_id, "");
        s.begin_provider_discovery("KITSUNE_TEST_NO_EXISTE_A");
        let fresh = vec![synth_model(
            "alpha-uno",
            "Alpha Uno",
            "Proveedor A",
            "KITSUNE_TEST_NO_EXISTE_A",
        )];
        assert!(s.apply_discovery_result("KITSUNE_TEST_NO_EXISTE_A", "Proveedor A", Ok(fresh)));
        assert_eq!(s.model_id, "alpha-uno");
        assert_eq!(s.telemetry.context_window, 64_000);
        assert_eq!(s.context_breakdown.window_tokens, 64_000);
    }

    #[test]
    fn discovery_fallido_transitorio_conserva_los_modelos_del_proveedor() {
        let models = vec![
            synth_model(
                "alpha-uno",
                "Alpha Uno",
                "Proveedor A",
                "KITSUNE_TEST_NO_EXISTE_A",
            ),
            synth_model(
                "beta-uno",
                "Beta Uno",
                "Proveedor B",
                "KITSUNE_TEST_NO_EXISTE_B",
            ),
        ];
        let creds = vec![
            synth_cred("KITSUNE_TEST_NO_EXISTE_A", "Proveedor A", "sk-a"),
            synth_cred("KITSUNE_TEST_NO_EXISTE_B", "Proveedor B", "sk-b"),
        ];
        let mut s = synth_state(models, creds);
        s.select_model_local("alpha-uno");
        s.begin_provider_discovery("KITSUNE_TEST_NO_EXISTE_A");
        let changed = s.apply_discovery_result(
            "KITSUNE_TEST_NO_EXISTE_A",
            "Proveedor A",
            Err("HTTP 429 Too Many Requests".into()),
        );
        assert!(
            !changed,
            "un fallo transitorio no debe alterar el catálogo existente"
        );
        assert!(
            s.models.iter().any(|m| m.id == "alpha-uno"),
            "los modelos ya descubiertos del proveedor se conservan"
        );
        assert_eq!(s.model_id, "alpha-uno", "la selección sigue siendo válida");
        assert!(matches!(
            s.provider_status("KITSUNE_TEST_NO_EXISTE_A"),
            Some(ProviderDiscoveryStatus::Error(_))
        ));
        assert!(
            s.model_groups()
                .iter()
                .any(|(label, _)| label == "Proveedor A")
        );

        // Resultado obsoleto (ya no está Loading): se ignora.
        let before = s.models.len();
        assert!(!s.apply_discovery_result(
            "KITSUNE_TEST_NO_EXISTE_A",
            "Proveedor A",
            Ok(vec![synth_model(
                "tarde",
                "Tarde",
                "Proveedor A",
                "KITSUNE_TEST_NO_EXISTE_A"
            )]),
        ));
        assert_eq!(s.models.len(), before);

        // Si el proveedor no tenía modelos, el fallo no marca cambio de catálogo
        // pero sí deja el estado en Error.
        s.begin_provider_discovery("KITSUNE_TEST_NO_EXISTE_C");
        assert!(!s.apply_discovery_result(
            "KITSUNE_TEST_NO_EXISTE_C",
            "Proveedor C",
            Err("sin red".into()),
        ));
        assert!(matches!(
            s.provider_status("KITSUNE_TEST_NO_EXISTE_C"),
            Some(ProviderDiscoveryStatus::Error(_))
        ));

        // Desconectar sí retira los modelos del proveedor (comportamiento distinto).
        s.begin_provider_discovery("KITSUNE_TEST_NO_EXISTE_A");
        s.clear_provider_discovery("KITSUNE_TEST_NO_EXISTE_A", "Proveedor A");
        assert!(s.models.iter().all(|m| m.provider_label != "Proveedor A"));
    }

    #[test]
    fn clear_provider_discovery_elimina_modelos_sin_restaurar_estaticos() {
        let models = vec![
            synth_model(
                "alpha-uno",
                "Alpha Uno",
                "Proveedor A",
                "KITSUNE_TEST_NO_EXISTE_A",
            ),
            synth_model(
                "beta-uno",
                "Beta Uno",
                "Proveedor B",
                "KITSUNE_TEST_NO_EXISTE_B",
            ),
        ];
        let creds = vec![
            synth_cred("KITSUNE_TEST_NO_EXISTE_A", "Proveedor A", "sk-a"),
            synth_cred("KITSUNE_TEST_NO_EXISTE_B", "Proveedor B", "sk-b"),
        ];
        let mut s = synth_state(models, creds);
        s.select_model_local("alpha-uno");
        s.begin_provider_discovery("KITSUNE_TEST_NO_EXISTE_A");
        s.clear_provider_discovery("KITSUNE_TEST_NO_EXISTE_A", "Proveedor A");
        assert!(s.provider_status("KITSUNE_TEST_NO_EXISTE_A").is_none());
        assert!(s.models.iter().all(|m| m.provider_label != "Proveedor A"));
        assert_eq!(s.model_id, "beta-uno");

        // Al quitar el último proveedor con modelos visibles se limpia la selección.
        s.clear_provider_discovery("KITSUNE_TEST_NO_EXISTE_B", "Proveedor B");
        assert!(s.models.is_empty());
        assert_eq!(s.model_id, "");
        assert_eq!(s.telemetry.context_window, 0);
        assert_eq!(s.current_model_label(), "Sin proveedor activo");
    }

    #[test]
    fn settings_modelos_oculta_ocultos_por_defecto_y_el_toggle_los_muestra() {
        let mut s = visibility_fixture();
        assert!(!s.show_hidden_models);
        assert_eq!(s.set_model_visible("alpha-dos", false), Ok(()));
        assert_eq!(s.hidden_active_model_count(), 1);

        // Por defecto Ajustes → Modelos solo lista visibles.
        let visible = s.settings_model_groups_filtered("");
        assert_eq!(visible.len(), 2);
        assert!(
            visible
                .iter()
                .all(|(_, ms)| ms.iter().all(|m| m.id != "alpha-dos"))
        );
        assert!(s.settings_model_groups_filtered("alpha-dos").is_empty());

        // Un oculto de proveedor inactivo no cuenta para el toggle.
        s.disabled_models.push("gamma-uno".to_string());
        assert_eq!(s.hidden_active_model_count(), 1);

        s.show_hidden_models = true;
        let all = s.settings_model_groups_filtered("");
        assert_eq!(all.len(), 2);
        assert_eq!(
            all[0].1.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["alpha-uno", "alpha-dos"]
        );
        let hidden = s.settings_model_groups_filtered("alpha-dos");
        assert_eq!(hidden.len(), 1);
        assert_eq!(hidden[0].1[0].id, "alpha-dos");
        assert!(s.settings_model_groups_filtered("gamma").is_empty());
    }

    #[test]
    fn auto_subagent_respeta_perfil_y_explicito() {
        let models = vec![
            synth_model(
                "gpt-4o-mini",
                "GPT-4o mini",
                "Proveedor A",
                "KITSUNE_TEST_NO_EXISTE_A",
            ),
            synth_model(
                "gpt-4o",
                "GPT-4o",
                "Proveedor A",
                "KITSUNE_TEST_NO_EXISTE_A",
            ),
        ];
        let creds = vec![synth_cred(
            "KITSUNE_TEST_NO_EXISTE_A",
            "Proveedor A",
            "sk-test-a",
        )];
        let mut s = synth_state(models, creds);

        s.subagent_profile = SubagentProfile::Smart;
        assert_eq!(
            s.auto_subagent_model().map(|m| m.id),
            Some("gpt-4o".to_string())
        );
        assert_eq!(
            s.auto_subagent_preview(SubagentProfile::Fast).map(|m| m.id),
            Some("gpt-4o-mini".to_string())
        );

        // Explícito activo manda sobre el perfil.
        s.subagent_model = Some("gpt-4o-mini".to_string());
        assert_eq!(
            s.auto_subagent_model().map(|m| m.id),
            Some("gpt-4o-mini".to_string())
        );
        // El preview ignora el explícito y usa el perfil indicado.
        assert_eq!(
            s.auto_subagent_preview(SubagentProfile::Smart)
                .map(|m| m.id),
            Some("gpt-4o".to_string())
        );
    }

    #[test]
    fn auto_subagent_excluye_modelos_ocultos() {
        let models = vec![
            synth_model(
                "gpt-4o-mini",
                "GPT-4o mini",
                "Proveedor A",
                "KITSUNE_TEST_NO_EXISTE_A",
            ),
            synth_model(
                "gpt-4o",
                "GPT-4o",
                "Proveedor A",
                "KITSUNE_TEST_NO_EXISTE_A",
            ),
        ];
        let creds = vec![synth_cred(
            "KITSUNE_TEST_NO_EXISTE_A",
            "Proveedor A",
            "sk-test-a",
        )];
        let mut s = synth_state(models, creds);
        // Ocultar el modelo más potente: conserva su API key pero no es visible.
        assert_eq!(s.set_model_visible("gpt-4o", false), Ok(()));
        let hidden_spec = s
            .models
            .iter()
            .find(|m| m.id == "gpt-4o")
            .cloned()
            .expect("modelo sintético gpt-4o");
        assert!(s.model_has_key(&hidden_spec), "sigue teniendo key activa");
        assert!(!s.model_is_visible(&hidden_spec));

        // El perfil auto (Smart) no elige el modelo oculto aunque tenga key.
        s.subagent_profile = SubagentProfile::Smart;
        assert_eq!(
            s.auto_subagent_model().map(|m| m.id),
            Some("gpt-4o-mini".to_string())
        );
        assert_eq!(
            s.auto_subagent_preview(SubagentProfile::Smart)
                .map(|m| m.id),
            Some("gpt-4o-mini".to_string())
        );
        // Un explícito oculto se ignora y cae al perfil entre los visibles.
        s.subagent_model = Some("gpt-4o".to_string());
        assert_eq!(
            s.auto_subagent_model().map(|m| m.id),
            Some("gpt-4o-mini".to_string())
        );
        // Al volver a mostrarlo, el explícito vuelve a resolver a gpt-4o.
        assert_eq!(s.set_model_visible("gpt-4o", true), Ok(()));
        assert_eq!(
            s.auto_subagent_model().map(|m| m.id),
            Some("gpt-4o".to_string())
        );
        // Con todos los modelos ocultos no se elige ninguno aunque tengan key.
        s.disabled_models = vec!["gpt-4o-mini".to_string(), "gpt-4o".to_string()];
        assert!(s.auto_subagent_model().is_none());
        assert!(s.auto_subagent_preview(SubagentProfile::Fast).is_none());
        assert!(s.auto_subagent_preview(SubagentProfile::Smart).is_none());
    }

    #[test]
    fn timeline_de_contexto_context_usage_y_cache_hit() {
        let mut s = state();
        // Ventana desconocida (0) -> 0% sin dividir ni estimar.
        s.telemetry.context_window = 0;
        s.telemetry.context_tokens = 0;
        s.context_breakdown = ContextBreakdown {
            total_tokens: 500,
            ..ContextBreakdown::default()
        };
        assert!(!s.context_window_known());
        assert_eq!(s.context_percent(), 0.0);

        s.telemetry.context_window = 1000;
        assert!(s.context_window_known());
        assert!(
            (s.context_percent() - 50.0).abs() < 0.01,
            "usa breakdown si context_tokens=0"
        );

        s.apply_event(AgentEvent::ContextUsage {
            breakdown: ContextBreakdown {
                messages_tokens: 300,
                system_tokens: 100,
                memory_tokens: 25,
                total_tokens: 425,
                window_tokens: 1000,
                ..ContextBreakdown::default()
            },
        });
        assert_eq!(s.context_breakdown.total_tokens, 425);
        assert_eq!(s.context_breakdown.used_total(), 300);
        assert_eq!(s.context_breakdown.memory_tokens, 25);
        assert_eq!(
            s.context_breakdown.config_total(),
            125,
            "memory_tokens forma parte de config_total"
        );

        let mut t1 = UsageTelemetry {
            prompt_tokens: 200,
            cache_read_tokens: 50,
            context_tokens: 100,
            context_window: 1000,
            session_cost_usd: 0.01,
            ..UsageTelemetry::default()
        };
        s.apply_event(AgentEvent::Usage {
            telemetry: t1.clone(),
        });
        assert_eq!(s.context_steps.len(), 1);
        assert_eq!(s.context_steps[0].added_tokens, 100);
        assert_eq!(s.context_steps[0].context_tokens, 100);
        assert!((s.context_steps[0].cost_usd - 0.01).abs() < 1e-9);
        assert_eq!(s.cache_hit_percent(), Some(25.0));

        t1.context_tokens = 160;
        t1.session_cost_usd = 0.02;
        s.apply_event(AgentEvent::Usage {
            telemetry: t1.clone(),
        });
        assert_eq!(s.context_steps[1].added_tokens, 60);
        assert!((s.context_steps[1].cost_usd - 0.02).abs() < 1e-9);

        // Ventana 0 desde el motor se guarda tal cual y context_percent = 0.
        s.apply_event(AgentEvent::Usage {
            telemetry: UsageTelemetry {
                context_tokens: 40,
                context_window: 0,
                ..UsageTelemetry::default()
            },
        });
        assert_eq!(s.telemetry.context_window, 0);
        assert_eq!(s.context_percent(), 0.0);
        assert_eq!(s.cache_hit_percent(), None);

        // Si el contexto encoge (compactación), added = context_tokens actual.
        let mut t2 = UsageTelemetry {
            context_tokens: 120,
            context_window: 1000,
            ..UsageTelemetry::default()
        };
        s.apply_event(AgentEvent::Usage {
            telemetry: t2.clone(),
        });
        assert_eq!(s.context_steps.last().unwrap().added_tokens, 80);
        t2.context_tokens = 30;
        s.apply_event(AgentEvent::Usage { telemetry: t2 });
        assert_eq!(s.context_steps.last().unwrap().added_tokens, 30);

        // Máximo 60 puntos: descarta los más viejos.
        for i in 0..70u64 {
            s.apply_event(AgentEvent::Usage {
                telemetry: UsageTelemetry {
                    context_tokens: i + 1,
                    context_window: 1000,
                    ..UsageTelemetry::default()
                },
            });
        }
        assert_eq!(s.context_steps.len(), MAX_CONTEXT_STEPS);
        assert_eq!(s.context_steps.last().unwrap().context_tokens, 70);
        assert_eq!(s.context_steps.first().unwrap().context_tokens, 11);

        // Helpers de ContextBreakdown.
        let mut b = ContextBreakdown::default();
        b.add_system_extra(40);
        assert_eq!(b.system_tokens, 40);
        assert_eq!(b.total_tokens, 40);
        assert_eq!(b.config_total(), 40);
        let mut mem = ContextBreakdown {
            memory_tokens: 18,
            ..ContextBreakdown::default()
        };
        mem.add_system_extra(2);
        assert_eq!(mem.config_total(), 20);
        let step = ContextStep {
            context_tokens: 10,
            added_tokens: 5,
            cost_usd: 0.001,
        };
        assert_eq!(step.added_tokens, 5);
    }

    #[test]
    fn keep_model_selection_valid_refresca_ventana_aunque_este_activo() {
        let models = vec![synth_model(
            "activo",
            "Activo",
            "Proveedor B",
            "KITSUNE_TEST_NO_EXISTE_B",
        )];
        let creds = vec![synth_cred(
            "KITSUNE_TEST_NO_EXISTE_B",
            "Proveedor B",
            "sk-test-b",
        )];
        let mut s = synth_state(models, creds);
        assert_eq!(s.model_id, "activo");
        s.telemetry.context_window = 1;
        s.context_breakdown.window_tokens = 1;
        s.keep_model_selection_valid();
        assert_eq!(s.model_id, "activo");
        assert_eq!(s.telemetry.context_window, 64_000);
        assert_eq!(s.context_breakdown.window_tokens, 64_000);

        // Ventana desconocida (0) se propaga tal cual, sin inventar 128k.
        s.models[0].context_window = 0;
        s.keep_model_selection_valid();
        assert_eq!(s.telemetry.context_window, 0);
        assert_eq!(s.context_breakdown.window_tokens, 0);
        assert_eq!(s.context_percent(), 0.0);

        // select_model_local también propaga la ventana y actualiza la pestaña activa.
        let mut s = state();
        s.models[0].context_window = 0;
        let id = s.models[0].id.clone();
        s.select_model_local(&id);
        assert_eq!(s.telemetry.context_window, 0);
        assert_eq!(s.context_breakdown.window_tokens, 0);
        assert_eq!(s.tabs[s.active_tab].model_id, id);
    }

    #[test]
    fn renombrar_y_buscar_pestanas() {
        let mut s = state();
        s.begin_prompt("Arregla el bug de sesiones");
        s.apply_event(AgentEvent::TurnStarted);
        s.apply_event(AgentEvent::StepStarted {
            turn_id: 1,
            iteration: 1,
        });
        s.apply_event(AgentEvent::TextDelta {
            turn_id: 1,
            delta: "Migración lista".into(),
        });
        s.apply_event(AgentEvent::TurnFinished {
            turn_id: 1,
            stop_reason: StopReason::Completed,
            verified: true,
            iterations: 1,
            error: None,
        });
        s.snapshot_active_tab();
        let idx = s.push_empty_tab();
        let _ = s.load_tab_snapshot(idx);
        s.begin_prompt_with_title("plantilla expandida", "Otra tarea de UI");
        s.push_user("texto adicional de interfaz");
        assert_eq!(s.tabs.len(), 2);
        assert_eq!(s.tabs[1].title, "Otra tarea de UI");
        assert_eq!(s.tabs[1].model_id, s.model_id);

        assert!(s.rename_tab(0, "  Bug de sesiones  "));
        assert_eq!(s.tabs[0].title, "Bug de sesiones");
        assert!(!s.rename_tab(0, "   "));
        assert!(!s.rename_tab(99, "x"));
        assert_eq!(s.tabs[0].title, "Bug de sesiones");
        let long = "t".repeat(120);
        assert!(s.rename_tab(0, &long));
        assert_eq!(s.tabs[0].title.chars().count(), 80);
        assert!(s.rename_tab(0, "Bug de sesiones"));

        assert_eq!(s.search_tabs(""), vec![0, 1]);
        assert_eq!(s.search_tabs("   "), vec![0, 1]);
        assert_eq!(s.search_tabs("bug"), vec![0]);
        assert_eq!(s.search_tabs("MIGRACIÓN"), vec![0]);
        assert_eq!(s.search_tabs("interfaz"), vec![1]);
        assert_eq!(s.search_tabs("ui adicional"), vec![1]);
        assert!(s.search_tabs("bug interfaz").is_empty());
    }

    #[test]
    fn exportar_y_cargar_v2_conserva_tool_cards_telemetria_contexto_y_modelo() {
        let models = vec![
            synth_model("alpha", "Alpha", "Proveedor A", "KITSUNE_TEST_NO_EXISTE_A"),
            synth_model("beta", "Beta", "Proveedor B", "KITSUNE_TEST_NO_EXISTE_B"),
        ];
        let creds = vec![
            synth_cred("KITSUNE_TEST_NO_EXISTE_A", "Proveedor A", "sk-a"),
            synth_cred("KITSUNE_TEST_NO_EXISTE_B", "Proveedor B", "sk-b"),
        ];
        let mut s = synth_state(models.clone(), creds.clone());
        s.begin_prompt("Arregla el bug");
        s.select_model_local("beta");
        s.apply_event(AgentEvent::TurnStarted);
        s.apply_event(AgentEvent::StepStarted {
            turn_id: 1,
            iteration: 1,
        });
        s.apply_event(AgentEvent::ToolStarted {
            turn_id: 1,
            call_id: "42".into(),
            tool: "edit_file".into(),
            cmd_preview: "a.rs".into(),
            path: Some("a.rs".into()),
        });
        s.apply_event(AgentEvent::ToolOutput {
            call_id: "42".into(),
            stream: OutputStream::Stdout,
            delta: "en vivo\n".into(),
        });
        s.apply_event(AgentEvent::ToolFinished {
            call_id: "42".into(),
            status: ToolStatus::Ok,
            duration_us: 10,
            raw_bytes: 5,
            compressed_bytes: 5,
            tokens_before: 2,
            tokens_after: 1,
            saved_tokens: 1,
            output: "ok".into(),
            artifact: None,
            diff: Some(DiffInfo {
                path: "a.rs".into(),
                before: "a".into(),
                after: "b".into(),
                added: 1,
                removed: 1,
            }),
        });
        s.apply_event(AgentEvent::TextDelta {
            turn_id: 1,
            delta: "Listo".into(),
        });
        s.apply_event(AgentEvent::Usage {
            telemetry: UsageTelemetry {
                prompt_tokens: 100,
                cache_read_tokens: 10,
                context_tokens: 250,
                context_window: 64_000,
                session_cost_usd: 0.03,
                ..UsageTelemetry::default()
            },
        });
        s.apply_event(AgentEvent::ContextUsage {
            breakdown: ContextBreakdown {
                files_tokens: 20,
                messages_tokens: 200,
                system_tokens: 30,
                total_tokens: 250,
                window_tokens: 64_000,
                ..ContextBreakdown::default()
            },
        });
        s.apply_event(AgentEvent::TurnFinished {
            turn_id: 1,
            stop_reason: StopReason::Completed,
            verified: true,
            iterations: 1,
            error: None,
        });
        s.apply_event(AgentEvent::Checkpoint {
            turn_id: 1,
            path: "a.rs".into(),
            existed: true,
            before: "a".into(),
        });
        s.snapshot_active_tab();

        let exported = s.export_sessions();
        assert_eq!(exported.len(), 1);
        let exp = &exported[0];
        assert_eq!(exp.model_id, "beta");
        assert_eq!(exp.telemetry.context_tokens, 250);
        assert_eq!(exp.telemetry.context_window, 64_000);
        assert_eq!(exp.telemetry.session_cost_usd, 0.03);
        assert_eq!(exp.context_breakdown.total_tokens, 250);
        assert_eq!(exp.context_steps.len(), 1);
        assert_eq!(exp.turns, 1);
        assert_eq!(exp.last_iterations, 1);
        assert_eq!(exp.last_stop, Some(StopReason::Completed));
        assert_eq!(exp.checkpoints.len(), 1);
        assert!(exp.updated_at > 0);
        // La salida en vivo no debe persistirse.
        let tool = exp
            .messages
            .iter()
            .find_map(|m| match m {
                UiMessage::Assistant { tools, .. } => tools.first().cloned(),
                _ => None,
            })
            .expect("tool card");
        assert_eq!(tool.live_output, "");
        assert_eq!(tool.output, "ok");
        assert_eq!(tool.diff.as_ref().map(|d| d.path.as_str()), Some("a.rs"));

        // Nuevo arranque (modelo por defecto alpha): restaura snapshot completo.
        let mut fresh = synth_state(models.clone(), creds.clone());
        assert_eq!(fresh.model_id, "alpha");
        fresh.load_persisted_sessions(exported);
        assert_eq!(fresh.tabs.len(), 1);
        assert!(!fresh.has_active_tab(), "sigue en bienvenida hasta abrirla");
        let tab = &fresh.tabs[0];
        assert_eq!(tab.model_id, "beta");
        assert_eq!(tab.telemetry.context_tokens, 250);
        assert_eq!(tab.context_breakdown.total_tokens, 250);
        assert_eq!(tab.context_steps.len(), 1);
        assert_eq!(tab.checkpoints.len(), 1);
        assert_eq!(tab.turns, 1);
        assert!(
            fresh.next_id > 42,
            "next_id={} debe superar call_id=42",
            fresh.next_id
        );

        let changed = fresh.load_tab_snapshot(0);
        assert_eq!(changed, Some("beta".to_string()));
        assert_eq!(fresh.model_id, "beta");
        assert_eq!(fresh.telemetry.context_window, 64_000);
        assert_eq!(fresh.context_breakdown.window_tokens, 64_000);
        assert_eq!(fresh.context_breakdown.total_tokens, 250);
        assert_eq!(fresh.context_steps.len(), 1);
        let (text, tools) = fresh
            .messages
            .iter()
            .find_map(|m| match m {
                UiMessage::Assistant { text, tools, .. } => Some((text.clone(), tools.clone())),
                _ => None,
            })
            .expect("assistant");
        assert_eq!(text, "Listo");
        assert_eq!(tools.len(), 1);
        assert_eq!(
            tools[0].diff.as_ref().map(|d| d.path.as_str()),
            Some("a.rs")
        );
    }

    #[test]
    fn recargar_y_revertir_archivo_del_inspector() {
        let dir =
            std::env::temp_dir().join(format!("kitsune-state-inspector-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "nuevo\n").unwrap();
        let mut s = AppState::new(
            dir.clone(),
            build_catalog(),
            0,
            AutonomyMode::AutoApprove,
            String::new(),
        );
        s.open_inspector_file("a.txt", false).unwrap();
        s.register_checkpoint(Checkpoint {
            turn_id: 1,
            path: "a.txt".into(),
            existed: true,
            before: "viejo\n".into(),
        });
        let idx = s
            .inspector_tabs
            .iter()
            .position(|t| t.path == "a.txt")
            .expect("tab a.txt");
        // El archivo cambia fuera del agente: recargar actualiza content y diff.
        std::fs::write(dir.join("a.txt"), "otro\n").unwrap();
        s.reload_inspector_tab(idx).unwrap();
        let tab = &s.inspector_tabs[idx];
        assert_eq!(tab.content.as_deref(), Some("otro\n"));
        let diff = tab.diff.as_ref().expect("diff");
        assert_eq!(diff.before, "viejo\n");
        assert_eq!(diff.after, "otro\n");
        let (added, removed) = crate::diff_util::diff_stats("viejo\n", "otro\n");
        assert_eq!((diff.added, diff.removed), (added, removed));
        assert!(tab.show_diff);
        assert!(s.reload_inspector_tab(99).is_err());

        // Revertir: vuelve a "viejo\n", limpia diff y checkpoints de la ruta.
        s.revert_inspector_file(idx).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("a.txt")).unwrap(),
            "viejo\n"
        );
        let tab = &s.inspector_tabs[idx];
        assert_eq!(tab.content.as_deref(), Some("viejo\n"));
        assert!(tab.diff.is_none());
        assert!(!tab.show_diff);
        assert!(s.checkpoints.iter().all(|c| c.path != "a.txt"));

        // Archivo nuevo (existed=false): revertir lo borra.
        std::fs::write(dir.join("b.txt"), "creado\n").unwrap();
        s.register_checkpoint(Checkpoint {
            turn_id: 2,
            path: "b.txt".into(),
            existed: false,
            before: String::new(),
        });
        let idx_b = s
            .inspector_tabs
            .iter()
            .position(|t| t.path == "b.txt")
            .expect("tab b.txt");
        s.revert_inspector_file(idx_b).unwrap();
        assert!(!dir.join("b.txt").exists());
        assert!(s.inspector_tabs[idx_b].diff.is_none());

        // Sin diff ni checkpoint -> error.
        std::fs::write(dir.join("c.txt"), "x\n").unwrap();
        s.open_inspector_file("c.txt", false).unwrap();
        let idx_c = s
            .inspector_tabs
            .iter()
            .position(|t| t.path == "c.txt")
            .expect("tab c.txt");
        assert!(s.revert_inspector_file(idx_c).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn question_request(id: u64) -> QuestionRequest {
        QuestionRequest {
            id,
            header: "Decisión".into(),
            question: "¿Qué opción prefieres?".into(),
            options: vec![
                crate::agent::events::QuestionOption {
                    label: "A".into(),
                    description: "Primera".into(),
                },
                crate::agent::events::QuestionOption {
                    label: "B".into(),
                    description: String::new(),
                },
            ],
        }
    }

    #[test]
    fn question_requested_guarda_pending_y_resolved_limpia_solo_su_id() {
        let mut s = state();
        assert!(s.pending_question.is_none());
        s.apply_event(AgentEvent::QuestionRequested {
            request: question_request(5),
        });
        let pending = s.pending_question.as_ref().expect("pregunta pendiente");
        assert_eq!(pending.id, 5);
        assert_eq!(pending.question, "¿Qué opción prefieres?");
        assert_eq!(pending.options.len(), 2);

        // Un id distinto no la resuelve.
        s.apply_event(AgentEvent::QuestionResolved { request_id: 4 });
        assert!(
            s.pending_question.as_ref().is_some_and(|q| q.id == 5),
            "un id distinto no debe limpiar la pregunta"
        );
        // El id correcto la limpia.
        s.apply_event(AgentEvent::QuestionResolved { request_id: 5 });
        assert!(s.pending_question.is_none());

        // También se limpia al terminar el turno o reiniciar la sesión.
        s.apply_event(AgentEvent::QuestionRequested {
            request: question_request(6),
        });
        s.apply_event(AgentEvent::TurnFinished {
            turn_id: 1,
            stop_reason: StopReason::Cancelled,
            verified: true,
            iterations: 1,
            error: None,
        });
        assert!(s.pending_question.is_none());
        s.apply_event(AgentEvent::QuestionRequested {
            request: question_request(7),
        });
        s.reset_visible_session();
        assert!(s.pending_question.is_none());
    }

    #[test]
    fn propuestas_pendientes_son_globales_y_no_se_resetean_con_la_vista() {
        let mut s = state();
        assert_eq!(s.pending_proposals, 0);
        s.apply_event(AgentEvent::ProposalsUpdated { pending: 3 });
        assert_eq!(s.pending_proposals, 3);
        s.reset_visible_session();
        assert_eq!(
            s.pending_proposals, 3,
            "las propuestas pendientes son globales y viven en disco"
        );
        s.apply_event(AgentEvent::ProposalsUpdated { pending: 0 });
        assert_eq!(s.pending_proposals, 0);
    }

    #[test]
    fn settings_section_memoria_y_aprendizaje() {
        assert_eq!(SettingsSection::ALL.len(), 9);
        assert!(SettingsSection::ALL.contains(&SettingsSection::Memory));
        let pos = |section: SettingsSection| {
            SettingsSection::ALL
                .iter()
                .position(|s| *s == section)
                .unwrap_or(usize::MAX)
        };
        assert!(pos(SettingsSection::Extensions) < pos(SettingsSection::Memory));
        assert!(pos(SettingsSection::Memory) < pos(SettingsSection::Shortcuts));
        assert_eq!(SettingsSection::Memory.label(), "Memoria y aprendizaje");
        for query in [
            "memoria",
            "recuerdos",
            "propuestas",
            "aprendizaje",
            "skills",
        ] {
            assert!(
                SettingsSection::Memory.matches(query),
                "la búsqueda '{query}' debe encontrar Memoria y aprendizaje"
            );
        }
        assert!(!SettingsSection::Memory.matches("proveedores"));
        for query in ["mcp", "plugins", "servidores", "externos"] {
            assert!(
                SettingsSection::Extensions.matches(query),
                "la búsqueda '{query}' debe encontrar Extensiones & Skills"
            );
        }
    }

    #[test]
    fn mcp_status_actualiza_servidores_sin_cambiar_mensajes() {
        let mut s = state();
        let mut status = crate::agent::mcp::McpServerStatus {
            name: "docs".into(),
            command: "docs-mcp".into(),
            enabled: true,
            state: "activo".into(),
            error: None,
            tools: vec![crate::agent::mcp::McpToolInfo {
                name: "buscar".into(),
                full_name: "mcp__docs__buscar".into(),
                description: "Busca documentación".into(),
            }],
            source: "mcp.json".into(),
        };
        let changed = s.apply_event(AgentEvent::McpStatus {
            servers: vec![status.clone()],
        });
        assert!(!changed, "McpStatus no altera los mensajes");
        assert_eq!(s.mcp_servers, vec![status.clone()]);

        status.state = "error".into();
        status.error = Some("proceso terminado".into());
        status.tools.clear();
        let changed = s.apply_event(AgentEvent::McpStatus {
            servers: vec![status.clone()],
        });
        assert!(!changed);
        assert_eq!(s.mcp_servers, vec![status]);

        // Sin servidores vuelve a quedar vacío.
        assert!(!s.apply_event(AgentEvent::McpStatus {
            servers: Vec::new()
        }));
        assert!(s.mcp_servers.is_empty());
    }

    fn test_state_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kitsune-state-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn normalizacion_de_rutas_para_confianza() {
        let dir = test_state_dir("trust-norm");
        let expected = normalize_trusted_path(&dir);
        let canonical = std::fs::canonicalize(&dir).unwrap();
        assert_eq!(normalize_trusted_path(&canonical), expected);
        // Separador final redundante.
        let with_sep = PathBuf::from(format!("{}{}", dir.display(), std::path::MAIN_SEPARATOR));
        assert_eq!(normalize_trusted_path(&with_sep), expected);
        #[cfg(windows)]
        {
            let plain = crate::clean_windows_path(canonical.clone());
            let verbatim = PathBuf::from(format!(r"\\?\{}", plain.display()));
            assert_eq!(normalize_trusted_path(&verbatim), expected);
            let upper = PathBuf::from(plain.to_string_lossy().to_ascii_uppercase());
            assert_eq!(normalize_trusted_path(&upper), expected);
            assert!(!expected.starts_with(r"\\?\"));
            assert!(!expected.chars().any(|c| c.is_ascii_uppercase()));
            assert!(!expected.ends_with('\\'));
        }
        // Ruta inexistente: no entra en pánico y conserva el texto normalizado.
        let missing = normalize_trusted_path(Path::new("carpeta/que no/existe"));
        assert!(missing.contains("carpeta"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn confianza_de_workspace_se_marca_desmarca_y_recalcula_al_cambiar() {
        let base = test_state_dir("trust");
        let ws_a = base.join("ProyectoA");
        let ws_b = base.join("ProyectoB");
        std::fs::create_dir_all(&ws_a).unwrap();
        std::fs::create_dir_all(&ws_b).unwrap();
        let mut s = AppState::new(
            ws_a.clone(),
            build_catalog(),
            0,
            AutonomyMode::AutoApprove,
            String::new(),
        );
        assert!(s.trusted_workspaces.is_empty());
        assert!(!s.workspace_trusted);
        assert!(!s.is_workspace_trusted());

        s.set_workspace_trusted(true);
        assert!(s.workspace_trusted);
        assert!(s.is_workspace_trusted());
        assert_eq!(s.trusted_workspaces, vec![normalize_trusted_path(&ws_a)]);
        // Marcar de nuevo no duplica.
        s.set_workspace_trusted(true);
        assert_eq!(s.trusted_workspaces.len(), 1);
        // Una ruta equivalente (verbatim/mayúsculas/separador final) sigue confiada.
        let alt = if cfg!(windows) {
            PathBuf::from(format!(
                r"\\?\{}",
                ws_a.to_string_lossy().to_ascii_uppercase()
            ))
        } else {
            PathBuf::from(format!("{}{}", ws_a.display(), std::path::MAIN_SEPARATOR))
        };
        s.workspace = alt;
        assert!(s.is_workspace_trusted());
        s.set_workspace_trusted(false);
        assert!(!s.workspace_trusted);
        assert!(s.trusted_workspaces.is_empty());

        // Cambiar de workspace recalcula el estado de confianza.
        s.workspace = ws_a.clone();
        s.set_workspace_trusted(true);
        assert!(s.workspace_trusted);
        s.apply_event(AgentEvent::WorkspaceChanged { path: ws_b.clone() });
        assert_eq!(s.workspace, ws_b);
        assert!(
            !s.workspace_trusted,
            "otro workspace no hereda la confianza del anterior"
        );
        s.apply_event(AgentEvent::WorkspaceChanged { path: ws_a.clone() });
        assert!(
            s.workspace_trusted,
            "volver al workspace confiado reactiva la confianza"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn inspector_rechaza_rutas_fuera_del_workspace_y_symlinks() {
        let base = test_state_dir("jail");
        let ws = base.join("ws");
        let outside = base.join("outside");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let secret = outside.join("secreto.txt");
        std::fs::write(&secret, "secreto\n").unwrap();
        let inside = ws.join("a.txt");
        std::fs::write(&inside, "hola\n").unwrap();

        let mut s = AppState::new(
            ws.clone(),
            build_catalog(),
            0,
            AutonomyMode::AutoApprove,
            String::new(),
        );
        // Ruta relativa normal: funciona.
        assert_eq!(
            s.read_workspace_file("a.txt").unwrap(),
            ("hola\n".to_string(), false)
        );
        assert!(s.open_inspector_file("a.txt", false).is_ok());
        assert!(s.open_inspector_file("./a.txt", false).is_ok());
        // Absoluta dentro del workspace: permitida (canonicalizada).
        let inside_abs = std::fs::canonicalize(&inside).unwrap();
        assert_eq!(
            s.read_workspace_file(inside_abs.to_string_lossy().as_ref())
                .unwrap()
                .0,
            "hola\n"
        );
        // Absoluta fuera: rechazada aunque exista.
        let secret_abs = std::fs::canonicalize(&secret).unwrap();
        assert_eq!(
            s.read_workspace_file(secret_abs.to_string_lossy().as_ref())
                .unwrap_err(),
            "Ruta fuera del workspace."
        );
        assert!(
            s.open_inspector_file(secret_abs.to_string_lossy().as_ref(), false)
                .is_err()
        );
        // `..`, vacías, directorios y archivos inexistentes: rechazados.
        let escape_rel = "../outside/secreto.txt";
        assert_eq!(
            s.read_workspace_file(escape_rel).unwrap_err(),
            "Ruta fuera del workspace."
        );
        assert!(s.workspace_join_safe(escape_rel).is_none());
        assert!(s.workspace_join_safe("../secreto.txt").is_none());
        assert_eq!(
            s.read_workspace_file("").unwrap_err(),
            "Ruta fuera del workspace."
        );
        assert!(s.read_workspace_file(".").is_err());
        assert!(s.read_workspace_file("no-existe.txt").is_err());
        // Archivo nuevo aún inexistente dentro del workspace: ruta segura.
        let root_clean = crate::clean_windows_path(std::fs::canonicalize(&ws).unwrap());
        let new_path = s
            .workspace_join_safe("sub/nuevo.txt")
            .expect("ruta interna nueva");
        assert!(new_path.starts_with(&root_clean));
        assert!(new_path.ends_with("nuevo.txt"));
        // Symlink interno apuntando fuera: rechazado (si el SO permite crearlo).
        let link = ws.join("link.txt");
        #[cfg(unix)]
        let created = std::os::unix::fs::symlink(&secret, &link).is_ok();
        #[cfg(windows)]
        let created = std::os::windows::fs::symlink_file(&secret, &link).is_ok();
        #[cfg(not(any(unix, windows)))]
        let created = false;
        if created {
            assert_eq!(
                s.read_workspace_file("link.txt").unwrap_err(),
                "Ruta fuera del workspace."
            );
            assert!(s.workspace_join_safe("link.txt").is_none());
            assert!(s.open_inspector_file("link.txt", false).is_err());

            // Symlink colgante hacia fuera: tampoco permite escribir leyendo.
            let dangling = ws.join("colgante.txt");
            let missing = outside.join("no-existe.txt");
            #[cfg(unix)]
            let dangling_created = std::os::unix::fs::symlink(&missing, &dangling).is_ok();
            #[cfg(windows)]
            let dangling_created = std::os::windows::fs::symlink_file(&missing, &dangling).is_ok();
            #[cfg(not(any(unix, windows)))]
            let dangling_created = false;
            if dangling_created {
                assert!(s.workspace_join_safe("colgante.txt").is_none());
                assert!(s.read_workspace_file("colgante.txt").is_err());
            }

            // Directorio symlink hacia fuera: un archivo nuevo dentro escapa.
            let dir_link = ws.join("dir_link");
            #[cfg(unix)]
            let dir_link_created = std::os::unix::fs::symlink(&outside, &dir_link).is_ok();
            #[cfg(windows)]
            let dir_link_created = std::os::windows::fs::symlink_dir(&outside, &dir_link).is_ok();
            #[cfg(not(any(unix, windows)))]
            let dir_link_created = false;
            if dir_link_created {
                assert!(s.workspace_join_safe("dir_link/nuevo.txt").is_none());
                assert!(s.read_workspace_file("dir_link/secreto.txt").is_err());
            }
        }
        // Symlink interno apuntando dentro: sí se permite.
        let inside_link = ws.join("alias.txt");
        #[cfg(unix)]
        let inside_created = std::os::unix::fs::symlink(&inside, &inside_link).is_ok();
        #[cfg(windows)]
        let inside_created = std::os::windows::fs::symlink_file(&inside, &inside_link).is_ok();
        #[cfg(not(any(unix, windows)))]
        let inside_created = false;
        if inside_created {
            assert_eq!(s.read_workspace_file("alias.txt").unwrap().0, "hola\n");
            assert!(s.workspace_join_safe("alias.txt").is_some());
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn historial_deduplica_respuestas_identicas_consecutivas() {
        let mut s = state();
        s.push_user("hola");
        s.apply_event(AgentEvent::TurnStarted);
        s.apply_event(AgentEvent::StepStarted {
            turn_id: 1,
            iteration: 1,
        });
        s.apply_event(AgentEvent::TextDelta {
            turn_id: 1,
            delta: "Listo   ahora".into(),
        });
        s.apply_event(AgentEvent::StepStarted {
            turn_id: 1,
            iteration: 2,
        });
        s.apply_event(AgentEvent::TextDelta {
            turn_id: 1,
            delta: "Listo ahora".into(),
        });
        // Reintento idéntico (tras colapsar espacios): no se duplica.
        assert_eq!(
            AppState::history_from_messages(&s.messages),
            vec![("hola".to_string(), "Listo   ahora".to_string())]
        );
        // Un reintento idéntico más tampoco duplica; una respuesta distinta sí
        // se concatena.
        s.apply_event(AgentEvent::StepStarted {
            turn_id: 1,
            iteration: 3,
        });
        s.apply_event(AgentEvent::TextDelta {
            turn_id: 1,
            delta: "Listo ahora".into(),
        });
        s.apply_event(AgentEvent::StepStarted {
            turn_id: 1,
            iteration: 4,
        });
        s.apply_event(AgentEvent::TextDelta {
            turn_id: 1,
            delta: "Extra".into(),
        });
        assert_eq!(
            AppState::history_from_messages(&s.messages),
            vec![("hola".to_string(), "Listo   ahora\n\nExtra".to_string())]
        );
    }

    #[test]
    fn turn_finished_limpia_pasos_vacios_y_marca_la_ultima_respuesta_con_contenido() {
        let mut s = state();
        s.begin_prompt("hola");
        s.apply_event(AgentEvent::TurnStarted);
        s.apply_event(AgentEvent::StepStarted {
            turn_id: 1,
            iteration: 1,
        });
        s.apply_event(AgentEvent::TextDelta {
            turn_id: 1,
            delta: "Primera parte".into(),
        });
        // Pasos posteriores sin texto/razonamiento/herramientas: cáscaras vacías.
        s.apply_event(AgentEvent::StepStarted {
            turn_id: 1,
            iteration: 2,
        });
        s.apply_event(AgentEvent::StepStarted {
            turn_id: 1,
            iteration: 3,
        });
        s.apply_event(AgentEvent::TurnFinished {
            turn_id: 1,
            stop_reason: StopReason::Completed,
            verified: true,
            iterations: 3,
            error: None,
        });
        let assistants: Vec<_> = s
            .messages
            .iter()
            .filter_map(|m| match m {
                UiMessage::Assistant {
                    iteration,
                    text,
                    verified,
                    stop_label,
                    streaming,
                    ..
                } => Some((
                    *iteration,
                    text.clone(),
                    *verified,
                    stop_label.clone(),
                    *streaming,
                )),
                _ => None,
            })
            .collect();
        assert_eq!(
            assistants.len(),
            1,
            "los pasos vacíos del final se descartan"
        );
        assert_eq!(assistants[0].0, 1);
        assert_eq!(assistants[0].1, "Primera parte");
        assert_eq!(assistants[0].2, Some(true));
        assert_eq!(assistants[0].3.as_deref(), Some("completado"));
        assert!(!assistants[0].4);
        assert!(
            !s.messages
                .iter()
                .any(|m| matches!(m, UiMessage::Notice { .. })),
            "si hubo respuesta no se añade aviso de cierre"
        );

        // Si el turno solo tuvo una cáscara vacía, se descarta y avisa el cierre.
        let mut vacio = state();
        vacio.begin_prompt("hola");
        vacio.apply_event(AgentEvent::TurnStarted);
        vacio.apply_event(AgentEvent::StepStarted {
            turn_id: 2,
            iteration: 1,
        });
        vacio.apply_event(AgentEvent::TurnFinished {
            turn_id: 2,
            stop_reason: StopReason::Cancelled,
            verified: false,
            iterations: 1,
            error: None,
        });
        assert!(
            !vacio
                .messages
                .iter()
                .any(|m| matches!(m, UiMessage::Assistant { .. })),
            "sin contenido no queda un paso vacío"
        );
        assert!(vacio.messages.iter().any(|m| matches!(
            m,
            UiMessage::Notice { text, is_error: true } if text.contains("cancelado")
        )));
    }
}
