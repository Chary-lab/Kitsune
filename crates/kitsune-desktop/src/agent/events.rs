//! Contratos de comunicación entre la UI GPUI y el motor agéntico.
//!
//! La UI nunca bloquea al motor y el motor nunca toca entidades de GPUI:
//! todo viaja como `Command` (UI → motor) y `AgentEvent` (motor → UI).

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::agent::models::ModelSpec;
use crate::agent::roles::{AgentBehavior, SubagentProfile};

/// Modo de autonomía elegido en el composer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutonomyMode {
    /// Pide confirmación antes de editar archivos, ejecutar shell o lanzar tools con efectos.
    #[default]
    Ask,
    /// Aprueba automáticamente lecturas, ediciones dentro del workspace, tools Blood y
    /// verificación; el shell solo se auto-aprueba si es un prefijo seguro.
    AutoApprove,
}

impl AutonomyMode {
    pub fn label(self) -> &'static str {
        match self {
            AutonomyMode::Ask => "Ask",
            AutonomyMode::AutoApprove => "Auto-Approve",
        }
    }

    pub fn toggled(self) -> Self {
        match self {
            AutonomyMode::Ask => AutonomyMode::AutoApprove,
            AutonomyMode::AutoApprove => AutonomyMode::Ask,
        }
    }
}

/// Modo agéntico estilo OpenCode: PLAN (solo lectura/análisis) vs BUILD (autónomo).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentMode {
    /// Ejecución autónoma completa con edición y verificación (acento Fuego-Zorro).
    #[default]
    Build,
    /// Solo lectura/análisis: sin ediciones ni shell (acento Cian Espíritu).
    Plan,
}

impl AgentMode {
    pub fn label(self) -> &'static str {
        match self {
            AgentMode::Plan => "PLAN",
            AgentMode::Build => "BUILD",
        }
    }

    pub fn is_plan(self) -> bool {
        self == AgentMode::Plan
    }

    pub fn toggled(self) -> Self {
        match self {
            AgentMode::Plan => AgentMode::Build,
            AgentMode::Build => AgentMode::Plan,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ApprovalDecision {
    Once,
    Session,
    Project,
    Reject,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RiskLevel {
    Low,
    Medium,
    High,
}

impl RiskLevel {
    pub fn label(self) -> &'static str {
        match self {
            RiskLevel::Low => "riesgo bajo",
            RiskLevel::Medium => "riesgo medio",
            RiskLevel::High => "riesgo alto",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ApprovalRequest {
    pub id: u64,
    pub tool: String,
    pub summary: String,
    pub command: String,
    pub risk: RiskLevel,
}

/// Opción sugerida para una pregunta del agente al usuario (`question`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionOption {
    pub label: String,
    #[serde(default)]
    pub description: String,
}

/// Pregunta del agente al usuario (estilo OpenCode): el usuario puede elegir
/// una opción sugerida o escribir una respuesta libre.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionRequest {
    pub id: u64,
    #[serde(default)]
    pub header: String,
    pub question: String,
    #[serde(default)]
    pub options: Vec<QuestionOption>,
}

/// Credencial de un proveedor configurada en Ajustes.
/// `env` coincide con la variable de entorno del catálogo (`OPENAI_API_KEY`,
/// `ANTHROPIC_API_KEY`, `NVIDIA_API_KEY`, `OPENROUTER_API_KEY`, `KITSUNE_API_KEY`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderCredential {
    #[serde(default)]
    pub env: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub base_url: String,
}

impl ProviderCredential {
    pub fn new(env: &str, label: &str) -> Self {
        Self {
            env: env.to_string(),
            label: label.to_string(),
            key: String::new(),
            base_url: String::new(),
        }
    }

    pub fn has_key(&self) -> bool {
        !self.key.trim().is_empty()
    }
}

/// Proveedores editables en la vista de Ajustes → Proveedores.
pub fn default_provider_credentials() -> Vec<ProviderCredential> {
    vec![
        ProviderCredential::new("NVIDIA_API_KEY", "NVIDIA NIM"),
        ProviderCredential::new("OPENAI_API_KEY", "OpenAI"),
        ProviderCredential::new("ANTHROPIC_API_KEY", "Anthropic"),
        ProviderCredential::new("OPENROUTER_API_KEY", "OpenRouter"),
        ProviderCredential::new("GROQ_API_KEY", "Groq"),
        ProviderCredential::new("DEEPSEEK_API_KEY", "DeepSeek"),
        ProviderCredential::new("MISTRAL_API_KEY", "Mistral"),
        ProviderCredential::new("XAI_API_KEY", "xAI"),
        ProviderCredential::new("TOGETHER_API_KEY", "Together AI"),
        ProviderCredential::new("FIREWORKS_API_KEY", "Fireworks"),
        ProviderCredential::new("OPENCODE_API_KEY", "OpenCode Zen"),
        ProviderCredential::new("OPENCODE_GO_API_KEY", "OpenCode Go"),
        ProviderCredential::new("KITSUNE_API_KEY", "Endpoint propio"),
    ]
}

/// Origen de la credencial efectiva de un proveedor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialSource {
    /// Key introducida en Ajustes durante esta sesión (persistida en preferencias).
    Session,
    /// Variable de entorno del proceso.
    Environment,
}

/// Conexión efectiva de una credencial (para mostrarla enmascarada en Ajustes).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderConnection {
    pub source: CredentialSource,
    /// Variable de entorno del proveedor (`cred.env`) o variable concreta leída.
    pub env: String,
    pub masked_key: String,
}

/// Enmascara un secreto para mostrarlo en la UI sin revelar su prefijo:
/// `"••••"` si tiene 8 caracteres o menos; si no, `"••••"` + los últimos 4.
pub fn mask_secret(secret: &str) -> String {
    let trimmed = secret.trim();
    let count = trimmed.chars().count();
    if count <= 8 {
        return "••••".to_string();
    }
    let tail: String = trimmed.chars().skip(count - 4).collect();
    format!("••••{tail}")
}

fn non_empty_env_key(name: &str) -> Option<String> {
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// Conexión efectiva de la credencial: key de sesión no vacía → `Session`
/// (aunque el proveedor esté desactivado: una key guardada explícitamente en
/// Ajustes sigue siendo una credencial de sesión); si el proveedor está
/// desactivado y no hay key de sesión → `None` (no se usa la variable de
/// entorno); si no, variable de entorno no vacía (`cred.env`; para
/// `OPENCODE_GO_API_KEY` también `OPENCODE_API_KEY`) → `Environment`; si no, `None`.
pub fn credential_connection_ex(
    cred: &ProviderCredential,
    provider_disabled: bool,
) -> Option<ProviderConnection> {
    let key = cred.key.trim();
    if !key.is_empty() {
        return Some(ProviderConnection {
            source: CredentialSource::Session,
            env: cred.env.clone(),
            masked_key: mask_secret(key),
        });
    }
    if provider_disabled {
        return None;
    }
    let env = cred.env.trim();
    let mut candidates: Vec<&str> = vec![env];
    if env.eq_ignore_ascii_case("OPENCODE_GO_API_KEY") {
        candidates.push("OPENCODE_API_KEY");
    }
    for name in candidates {
        if let Some(value) = non_empty_env_key(name) {
            return Some(ProviderConnection {
                source: CredentialSource::Environment,
                env: name.to_string(),
                masked_key: mask_secret(&value),
            });
        }
    }
    None
}

/// Conexión efectiva de la credencial sin proveedor desactivado.
#[allow(dead_code)]
pub fn credential_connection(cred: &ProviderCredential) -> Option<ProviderConnection> {
    credential_connection_ex(cred, false)
}

/// Comandos que la UI envía al motor.
#[derive(Clone, Debug)]
pub enum Command {
    Submit {
        text: String,
        mode: AutonomyMode,
        agent_mode: AgentMode,
        model: String,
        /// Adjuntos multimodales (imágenes/vídeos) enviados con el mensaje.
        attachments: Vec<crate::agent::context::Attachment>,
    },
    Cancel,
    Decide {
        request_id: u64,
        decision: ApprovalDecision,
    },
    /// Respuesta libre o etiqueta de opción a una pregunta del agente (`question`).
    AnswerQuestion {
        request_id: u64,
        answer: String,
    },
    Compact,
    NewSession,
    SetWorkspace {
        path: PathBuf,
    },
    /// Confianza explícita del workspace activo: habilita `.kitsune/permissions.json`
    /// y los servidores MCP del proyecto (`.kitsune/mcp.json` y plugins).
    SetWorkspaceTrust {
        trusted: bool,
    },
    SetModel {
        model: String,
    },
    SetMode {
        mode: AutonomyMode,
    },
    SetAgentMode {
        mode: AgentMode,
    },
    /// Nivel de esfuerzo de razonamiento solicitado al proveedor
    /// (`auto`, `off`, `low`, `medium`, `high`, `max`, `minimal`, `xhigh`, `none`).
    #[allow(dead_code)]
    SetReasoningEffort {
        effort: String,
    },
    /// Envío anónimo de mejoras del Data Flywheel (opt-in desde Ajustes → Preferencias).
    SetFlywheelOptIn {
        enabled: bool,
    },
    /// Instala silenciosamente Kitsune 1.0.0-0.8B en Kitsune Power (descarga + carga en
    /// segundo plano, sin bloquear la UI) al seleccionar el modelo local.
    WarmLocalModel,
    /// Ajustes en caliente desde la vista de Configuración (solo memoria de sesión).
    SetRuntimeConfig {
        api_key: String,
        base_url: String,
        max_steps: u32,
        max_turn_cost: f64,
        compact_pct: f32,
    },
    /// Credenciales por proveedor (NVIDIA NIM, OpenAI, Anthropic, OpenRouter, custom).
    SetProviderKeys {
        creds: Vec<ProviderCredential>,
    },
    /// Proveedores desactivados por el usuario (env o etiqueta). El motor no
    /// resuelve credenciales ni usa esos proveedores, ni siquiera vía entorno.
    SetDisabledProviders {
        providers: Vec<String>,
    },
    /// Modelo asignado al rol `spawn_subagent` (None = auto según perfil).
    SetSubagentModel {
        model: Option<String>,
    },
    /// Perfil automático para `spawn_subagent` (Rápido / Equilibrado / Inteligente).
    SetSubagentProfile {
        profile: SubagentProfile,
    },
    /// Estilo de trabajo del agente (Equilibrado / Directo / Exhaustivo / Proactivo).
    SetAgentBehavior {
        behavior: AgentBehavior,
    },
    /// Catálogo de modelos actualizado (incluye modelos descubiertos por API).
    SetModels {
        models: Vec<ModelSpec>,
        selected_model: String,
    },
    /// Extensiones activas: reglas AGENTS.md, skills SKILL.md y herramientas Blood.
    SetExtensions {
        agents_md: bool,
        skill_md: bool,
        disabled_tools: Vec<String>,
    },
    /// Configuración de servidores MCP (Ajustes → MCP): servidores y plugins
    /// deshabilitados y herramientas deshabilitadas (compartidas con Blood).
    SetMcpConfig {
        disabled_servers: Vec<String>,
        disabled_tools: Vec<String>,
        disabled_plugins: Vec<String>,
    },
    /// Recarga reglas, skills y memoria desde disco (p. ej. tras aprobar/borrar
    /// propuestas o editar archivos en Ajustes → Memoria y aprendizaje).
    ReloadWorkspaceContext,
    /// Restaura el contexto del motor al cambiar de pestaña de sesión,
    /// conservando la telemetría acumulada de esa pestaña.
    RestoreSession {
        history: Vec<(String, String)>,
        session_cost_usd: f64,
        compression_saved_tokens: u64,
        prune_saved_tokens: u64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolStatus {
    Ok,
    Error,
    Denied,
    Cancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputStream {
    Stdout,
    Stderr,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DiffInfo {
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub before: String,
    #[serde(default)]
    pub after: String,
    #[serde(default)]
    pub added: usize,
    #[serde(default)]
    pub removed: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    Completed,
    CompletedUnverified,
    MaxSteps,
    Cancelled,
    LoopBlocked,
    BudgetExceeded,
    ProviderError,
}

impl StopReason {
    pub fn label(self) -> &'static str {
        match self {
            StopReason::Completed => "completado",
            StopReason::CompletedUnverified => "completado sin verificar",
            StopReason::MaxSteps => "límite de pasos alcanzado",
            StopReason::Cancelled => "cancelado",
            StopReason::LoopBlocked => "bucle bloqueado",
            StopReason::BudgetExceeded => "presupuesto agotado",
            StopReason::ProviderError => "error del proveedor",
        }
    }
}

/// Telemetría agregada que la UI pinta en el HUD.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct UsageTelemetry {
    pub ttft_ms: Option<u64>,
    pub tps: f64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub context_tokens: u64,
    pub context_window: u64,
    pub turn_cost_usd: f64,
    pub session_cost_usd: f64,
    pub compression_saved_tokens: u64,
    pub prune_saved_tokens: u64,
}

/// Desglose del contexto usado por el agente (panel Contexto / Timeline).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ContextBreakdown {
    pub files_tokens: u64,
    pub subagents_tokens: u64,
    pub thinking_tokens: u64,
    pub shell_tokens: u64,
    pub images_tokens: u64,
    pub messages_tokens: u64,
    pub tool_catalog_tokens: u64,
    pub rules_tokens: u64,
    pub skills_tokens: u64,
    /// Tokens del bloque de memoria persistente (proyecto/global/usuario).
    #[serde(default)]
    pub memory_tokens: u64,
    pub system_tokens: u64,
    pub repo_map_tokens: u64,
    pub mcp_tokens: u64,
    pub total_tokens: u64,
    pub window_tokens: u64,
}

impl ContextBreakdown {
    /// Tokens de la conversación en curso (mensajes, archivos, subagentes,
    /// razonamiento, shell e imágenes).
    pub fn used_total(&self) -> u64 {
        self.files_tokens
            .saturating_add(self.subagents_tokens)
            .saturating_add(self.thinking_tokens)
            .saturating_add(self.shell_tokens)
            .saturating_add(self.images_tokens)
            .saturating_add(self.messages_tokens)
    }

    /// Tokens de configuración fija (catálogo de tools, reglas, skills,
    /// memoria persistente, system prompt, repo map y MCP).
    pub fn config_total(&self) -> u64 {
        self.tool_catalog_tokens
            .saturating_add(self.rules_tokens)
            .saturating_add(self.skills_tokens)
            .saturating_add(self.memory_tokens)
            .saturating_add(self.system_tokens)
            .saturating_add(self.repo_map_tokens)
            .saturating_add(self.mcp_tokens)
    }

    /// Suma tokens extra al bloque de sistema (p. ej. prompt de comportamiento
    /// o de modo PLAN) y al total.
    #[cfg(test)]
    pub fn add_system_extra(&mut self, extra: u64) {
        self.system_tokens = self.system_tokens.saturating_add(extra);
        self.total_tokens = self.total_tokens.saturating_add(extra);
    }
}

/// Punto de la serie temporal de contexto (un paso/turno).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ContextStep {
    pub context_tokens: u64,
    pub added_tokens: u64,
    pub cost_usd: f64,
}

/// Fase del motor local gratuito (descarga y carga del GGUF) que la UI refleja.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalModelPhase {
    Checking,
    Downloading,
    Loading,
    Ready,
    Error,
}

/// Eventos que el motor envía a la UI. Se procesan por lotes en el pump de GPUI.
#[derive(Clone, Debug)]
pub enum AgentEvent {
    TurnStarted,
    StepStarted {
        turn_id: u64,
        iteration: u32,
    },
    ReasoningDelta {
        turn_id: u64,
        delta: String,
    },
    TextDelta {
        turn_id: u64,
        delta: String,
    },
    ToolStarted {
        turn_id: u64,
        call_id: String,
        tool: String,
        cmd_preview: String,
        path: Option<String>,
    },
    ToolOutput {
        call_id: String,
        stream: OutputStream,
        delta: String,
    },
    ToolFinished {
        call_id: String,
        status: ToolStatus,
        duration_us: u64,
        raw_bytes: usize,
        compressed_bytes: usize,
        tokens_before: usize,
        tokens_after: usize,
        saved_tokens: usize,
        output: String,
        artifact: Option<String>,
        diff: Option<DiffInfo>,
    },
    ApprovalRequested {
        request: ApprovalRequest,
    },
    ApprovalResolved {
        request_id: u64,
    },
    /// El agente pide al usuario que elija una opción o escriba una respuesta.
    QuestionRequested {
        request: QuestionRequest,
    },
    /// La pregunta pendiente quedó resuelta (respondida, cancelada o rechazada).
    QuestionResolved {
        request_id: u64,
    },
    /// Snapshot previo a una escritura/edición para Rewind por turno.
    Checkpoint {
        turn_id: u64,
        path: String,
        existed: bool,
        before: String,
    },
    /// Archivos de reglas/skills detectados en el workspace (AGENTS.md, SKILL.md, .kitsune/…).
    SkillsLoaded {
        files: Vec<String>,
    },
    /// Estado de los servidores MCP configurados (activo/inactivo/error y tools).
    McpStatus {
        servers: Vec<crate::agent::mcp::McpServerStatus>,
    },
    /// Número actual de propuestas de aprendizaje (skills/recuerdos) pendientes
    /// de aprobación en Ajustes → Memoria y aprendizaje.
    ProposalsUpdated {
        pending: usize,
    },
    Compaction {
        before_tokens: usize,
        after_tokens: usize,
        summary: String,
    },
    /// Fin de una compactación manual (`Command::Compact`), con o sin cambios.
    CompactionDone,
    Usage {
        telemetry: UsageTelemetry,
    },
    /// Desglose del contexto calculado por el motor en cada paso.
    ContextUsage {
        breakdown: ContextBreakdown,
    },
    TurnFinished {
        turn_id: u64,
        stop_reason: StopReason,
        verified: bool,
        iterations: u32,
        error: Option<String>,
    },
    Notice {
        text: String,
        is_error: bool,
    },
    /// Progreso del motor local gratuito (descarga/carga del GGUF).
    LocalModelProgress {
        phase: LocalModelPhase,
        bytes: u64,
        total: u64,
        message: Option<String>,
    },
    WorkspaceChanged {
        path: PathBuf,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mask_secret_no_revela_prefijo() {
        assert_eq!(mask_secret(""), "••••");
        assert_eq!(mask_secret("12345678"), "••••");
        assert_eq!(mask_secret("123456789"), "••••6789");
        assert_eq!(mask_secret("sk-proj-abcdef123456"), "••••3456");
        assert_eq!(mask_secret("  abcdefghij  "), "••••ghij");
    }

    #[test]
    fn credential_connection_sesion_y_entorno_ausente() {
        let mut cred = ProviderCredential::new("KITSUNE_TEST_NO_EXISTE_KEY", "Test");
        // Sin key de sesión y con variable de entorno inexistente → None.
        assert!(credential_connection(&cred).is_none());
        // Proveedor desactivado sin key de sesión → None.
        assert!(credential_connection_ex(&cred, true).is_none());
        cred.key = "sk-session-secret-9876".into();
        let conn = credential_connection(&cred).expect("conexión de sesión");
        assert_eq!(conn.source, CredentialSource::Session);
        assert_eq!(conn.env, "KITSUNE_TEST_NO_EXISTE_KEY");
        assert_eq!(conn.masked_key, "••••9876");
        // Una key de sesión no vacía sigue siendo Session aunque el proveedor
        // esté desactivado (solo se bloquea el respaldo por entorno).
        let disabled = credential_connection_ex(&cred, true).expect("sesión aunque desactivado");
        assert_eq!(disabled.source, CredentialSource::Session);
        assert_eq!(disabled.masked_key, "••••9876");
    }

    #[test]
    fn credential_connection_desactivado_ignora_variable_de_entorno() {
        // Variable de entorno única para no depender del entorno real.
        let env_name = format!("KITSUNE_TEST_DISABLED_PROVIDER_{}", std::process::id());
        // SAFETY: variable única de este proceso usada solo por este test.
        unsafe { std::env::set_var(&env_name, "sk-entorno-secreto-123456") };
        let mut cred = ProviderCredential::new(&env_name, "Desactivado");
        let active = credential_connection(&cred).expect("entorno activo");
        assert_eq!(active.source, CredentialSource::Environment);
        assert_eq!(active.env, env_name);
        assert_eq!(active.masked_key, "••••3456");
        assert!(
            credential_connection_ex(&cred, true).is_none(),
            "un proveedor desactivado no debe exponer la variable de entorno"
        );
        cred.key = String::new();
        assert!(credential_connection_ex(&cred, true).is_none());
        // SAFETY: limpieza de la variable única del test.
        unsafe { std::env::remove_var(&env_name) };
    }

    #[test]
    fn proveedores_por_defecto_incluyen_nuevos_y_orden() {
        let creds = default_provider_credentials();
        let pos = |env: &str| creds.iter().position(|c| c.env == env).expect(env);
        assert!(pos("OPENROUTER_API_KEY") < pos("GROQ_API_KEY"));
        assert!(pos("GROQ_API_KEY") < pos("DEEPSEEK_API_KEY"));
        assert!(pos("DEEPSEEK_API_KEY") < pos("MISTRAL_API_KEY"));
        assert!(pos("MISTRAL_API_KEY") < pos("XAI_API_KEY"));
        assert!(pos("XAI_API_KEY") < pos("TOGETHER_API_KEY"));
        assert!(pos("TOGETHER_API_KEY") < pos("FIREWORKS_API_KEY"));
        assert!(pos("FIREWORKS_API_KEY") < pos("OPENCODE_API_KEY"));
        assert_eq!(
            creds
                .iter()
                .find(|c| c.env == "GROQ_API_KEY")
                .map(|c| c.label.as_str()),
            Some("Groq")
        );
    }

    #[test]
    fn serde_roundtrip_de_breakdown_telemetria_y_stop_reason() {
        let mut b = ContextBreakdown {
            files_tokens: 10,
            system_tokens: 5,
            total_tokens: 15,
            window_tokens: 0,
            ..ContextBreakdown::default()
        };
        b.add_system_extra(7);
        assert_eq!(b.system_tokens, 12);
        assert_eq!(b.total_tokens, 22);
        assert_eq!(b.used_total(), 10);
        assert_eq!(b.config_total(), 12);
        let json = serde_json::to_string(&b).unwrap();
        let back: ContextBreakdown = serde_json::from_str(&json).unwrap();
        assert_eq!(back.total_tokens, 22);
        assert_eq!(back.window_tokens, 0);
        assert_eq!(back.config_total(), 12);
        assert_eq!(back.memory_tokens, 0, "memory_tokens por defecto es 0");

        // La memoria persistente cuenta como configuración/contexto fijo.
        let with_memory = ContextBreakdown {
            memory_tokens: 9,
            skills_tokens: 4,
            ..ContextBreakdown::default()
        };
        assert_eq!(with_memory.config_total(), 13);
        let legacy: ContextBreakdown =
            serde_json::from_str(r#"{"system_tokens":7,"total_tokens":7}"#).unwrap();
        assert_eq!(legacy.memory_tokens, 0);
        assert_eq!(legacy.config_total(), 7);

        assert_eq!(
            serde_json::to_string(&StopReason::CompletedUnverified).unwrap(),
            "\"completed_unverified\""
        );
        assert_eq!(serde_json::to_string(&AgentMode::Plan).unwrap(), "\"plan\"");
        let partial: UsageTelemetry = serde_json::from_str("{\"prompt_tokens\":5}").unwrap();
        assert_eq!(partial.prompt_tokens, 5);
        assert_eq!(partial.context_window, 0);
        let step: ContextStep = serde_json::from_str("{}").unwrap();
        assert_eq!(step.context_tokens, 0);
    }

    #[test]
    fn question_request_serde_y_defaults() {
        let req = QuestionRequest {
            id: 7,
            header: "Alcance".into(),
            question: "¿Qué prefieres?".into(),
            options: vec![
                QuestionOption {
                    label: "Opción A".into(),
                    description: "Rápida".into(),
                },
                QuestionOption {
                    label: "Opción B".into(),
                    description: String::new(),
                },
            ],
        };
        let json = serde_json::to_string(&req).unwrap();
        let back: QuestionRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(back.id, 7);
        assert_eq!(back.question, "¿Qué prefieres?");
        assert_eq!(back.options, req.options);
        // Campos opcionales con default.
        let minimal: QuestionRequest =
            serde_json::from_str(r#"{"id":1,"question":"¿Sigo?"}"#).unwrap();
        assert_eq!(minimal.header, "");
        assert!(minimal.options.is_empty());
        let opt: QuestionOption = serde_json::from_str(r#"{"label":"Sí"}"#).unwrap();
        assert_eq!(opt.description, "");
    }
}
