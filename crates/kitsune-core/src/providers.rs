//! Gestión persistente de proveedores, API Keys, Base URLs, catálogo de
//! modelos y nivel de razonamiento.
//!
//! El archivo vive en `KITSUNE_HOME/providers.json` (fuera del workspace) y se
//! escribe con permisos restringidos al usuario. Las claves nunca se exponen a
//! herramientas ni a subprocesos; solo se leen aquí para construir clientes
//! HTTP del proveedor activo.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::harness::AgentBehavior;
use crate::Paths;

/// Identificadores de proveedor soportados (el modo local siempre está aparte).
pub const PROVIDER_IDS: &[&str] = &[
    "openai",
    "nvidia",
    "opencode",
    "opencode-go",
    "anthropic",
    "kilo",
    "openrouter",
    "ollama",
    "lmstudio",
    "custom",
];

/// Nivel de esfuerzo de razonamiento / pensamiento.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingEffort {
    #[default]
    Off,
    Low,
    Medium,
    High,
    XHigh,
}

impl ThinkingEffort {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" | "apagado" | "none" | "0" => Self::Off,
            "low" | "bajo" | "1" => Self::Low,
            "medium" | "medio" | "med" | "2" => Self::Medium,
            "high" | "alto" | "3" => Self::High,
            "xhigh" | "x-high" | "max" | "maximo" | "máximo" | "4" => Self::XHigh,
            _ => Self::Off,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
        }
    }

    pub fn label_es(self) -> &'static str {
        match self {
            Self::Off => "Apagado",
            Self::Low => "Bajo",
            Self::Medium => "Medio",
            Self::High => "Alto",
            Self::XHigh => "Máximo",
        }
    }

    pub fn level(self) -> i32 {
        match self {
            Self::Off => 0,
            Self::Low => 1,
            Self::Medium => 2,
            Self::High => 3,
            Self::XHigh => 4,
        }
    }

    pub fn from_level(level: i32) -> Self {
        match level {
            value if value <= 0 => Self::Off,
            1 => Self::Low,
            2 => Self::Medium,
            3 => Self::High,
            _ => Self::XHigh,
        }
    }

    /// Valor para `reasoning_effort` (OpenAI / gateways compatibles).
    pub fn api_effort(self) -> Option<&'static str> {
        match self {
            Self::Off => None,
            Self::Low => Some("low"),
            Self::Medium => Some("medium"),
            Self::High => Some("high"),
            Self::XHigh => Some("xhigh"),
        }
    }

    /// Presupuesto de tokens de pensamiento para Anthropic extended thinking.
    pub fn anthropic_budget(self) -> Option<u64> {
        match self {
            Self::Off => None,
            Self::Low => Some(1024),
            Self::Medium => Some(4096),
            Self::High => Some(8192),
            Self::XHigh => Some(16_384),
        }
    }
}

/// Configuración de un proveedor concreto.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ProviderConfig {
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub base_url: String,
    /// Modelo activo/preferido del proveedor (el catálogo vive en models_cache).
    #[serde(default)]
    pub model: String,
}

/// Estado persistente de proveedores y modelo activo.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProvidersStore {
    #[serde(default)]
    pub active_provider: String,
    #[serde(default)]
    pub active_model: String,
    #[serde(default)]
    pub thinking: ThinkingEffort,
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderConfig>,
    /// Proveedor elegido para los subagentes (vacío = heredar del activo).
    #[serde(default)]
    pub subagent_provider: String,
    /// Modelo elegido para los subagentes (vacío = heredar del activo).
    #[serde(default)]
    pub subagent_model: String,
    /// Ciclo POD activo (herramienta `pod`, advisor y recordatorio del turno).
    #[serde(default = "default_pod_enabled")]
    pub pod_enabled: bool,
    /// Comportamiento de trabajo del agente elegido en Ajustes.
    #[serde(default)]
    pub agent_behavior: AgentBehavior,
}

fn default_pod_enabled() -> bool {
    true
}

impl Default for ProvidersStore {
    fn default() -> Self {
        Self {
            active_provider: String::new(),
            active_model: String::new(),
            thinking: ThinkingEffort::Off,
            providers: BTreeMap::new(),
            subagent_provider: String::new(),
            subagent_model: String::new(),
            pod_enabled: true,
            agent_behavior: AgentBehavior::Balanced,
        }
    }
}

/// Datos por defecto de un proveedor.
pub struct ProviderDefaults {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub base_url: &'static str,
    pub model: &'static str,
    pub key_env: &'static str,
    pub base_env: &'static str,
}

/// Catálogo de proveedores con sus valores oficiales por defecto.
pub fn provider_defaults() -> Vec<ProviderDefaults> {
    vec![
        ProviderDefaults {
            id: "openai",
            name: "OpenAI",
            description: "API compatible OpenAI · /v1/chat/completions + /v1/models",
            base_url: "https://api.openai.com/v1",
            model: "gpt-4o-mini",
            key_env: "OPENAI_API_KEY",
            base_env: "OPENAI_BASE_URL",
        },
        ProviderDefaults {
            id: "nvidia",
            name: "NVIDIA NIM",
            description: "OpenAI-compatible · NIM endpoints",
            base_url: "https://integrate.api.nvidia.com/v1",
            model: "nvidia/nemotron-3.5-lightning-30b-a3b",
            key_env: "NVIDIA_API_KEY",
            base_env: "NVIDIA_BASE_URL",
        },
        ProviderDefaults {
            id: "opencode",
            name: "OpenCode (Zen)",
            description: "OpenCode API · gateway OpenAI-compatible (Zen) · /models",
            base_url: "https://opencode.ai/inference/openai/v1",
            model: "",
            key_env: "OPENCODE_API_KEY",
            base_env: "OPENCODE_BASE_URL",
        },
        ProviderDefaults {
            id: "opencode-go",
            name: "OpenCode Go",
            description: "OpenCode API · gateway OpenAI-compatible (Go) · /models",
            base_url: "https://opencode.ai/inference/go/openai/v1",
            model: "",
            key_env: "OPENCODE_API_KEY",
            base_env: "OPENCODE_GO_BASE_URL",
        },
        ProviderDefaults {
            id: "anthropic",
            name: "Anthropic",
            description: "Messages API · streaming SSE con tool_use",
            base_url: "https://api.anthropic.com",
            model: "claude-sonnet-4-20250514",
            key_env: "ANTHROPIC_API_KEY",
            base_env: "ANTHROPIC_BASE_URL",
        },
        ProviderDefaults {
            id: "kilo",
            name: "Kilo Gateway",
            description: "Gateway OpenAI-compatible · /models",
            base_url: "https://api.kilo.ai/api/gateway",
            model: "kilo/auto",
            key_env: "KILO_API_KEY",
            base_env: "KILO_BASE_URL",
        },
        ProviderDefaults {
            id: "openrouter",
            name: "OpenRouter",
            description: "Catálogo universal de modelos · /api/v1/models",
            base_url: "https://openrouter.ai/api/v1",
            model: "",
            key_env: "OPENROUTER_API_KEY",
            base_env: "OPENROUTER_BASE_URL",
        },
        ProviderDefaults {
            id: "ollama",
            name: "Ollama",
            description: "Servidor local OpenAI-compatible · /v1/models",
            base_url: "http://127.0.0.1:11434/v1",
            model: "",
            key_env: "OLLAMA_API_KEY",
            base_env: "OLLAMA_BASE_URL",
        },
        ProviderDefaults {
            id: "lmstudio",
            name: "LM Studio",
            description: "Servidor local OpenAI-compatible · /v1/models",
            base_url: "http://127.0.0.1:1234/v1",
            model: "",
            key_env: "LMSTUDIO_API_KEY",
            base_env: "LMSTUDIO_BASE_URL",
        },
        ProviderDefaults {
            id: "custom",
            name: "Custom OpenAI-Compatible",
            description: "Endpoint propio compatible con /chat/completions",
            base_url: "http://127.0.0.1:8000/v1",
            model: "",
            key_env: "CUSTOM_API_KEY",
            base_env: "CUSTOM_BASE_URL",
        },
    ]
}

/// Busca los valores por defecto de un proveedor.
pub fn defaults_for(provider: &str) -> Option<ProviderDefaults> {
    let key = normalize_provider_id(provider);
    provider_defaults().into_iter().find(|item| item.id == key)
}

/// Normaliza alias habituales a un id canónico.
pub fn normalize_provider_id(provider: &str) -> &'static str {
    match provider.trim().to_ascii_lowercase().as_str() {
        "openai" | "openai-compatible" | "auto" => "openai",
        "nvidia" | "nim" | "nvidia-nim" => "nvidia",
        "opencode" | "opencode-zen" | "opencode-ai" | "zen" => "opencode",
        "opencode-go" | "opencode_go" | "opencodego" => "opencode-go",
        "anthropic" | "claude" => "anthropic",
        "kilo" | "kilo-gateway" | "kilocode" => "kilo",
        "openrouter" | "open-router" => "openrouter",
        "ollama" | "localhost-ollama" => "ollama",
        "lmstudio" | "lm-studio" => "lmstudio",
        "custom" | "openai-compat" | "local-openai" => "custom",
        _ => "custom",
    }
}

fn env_nonempty(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .filter(|value| !value.trim().is_empty())
}

/// Ruta del archivo persistente de proveedores.
pub fn providers_path(paths: &Paths) -> std::path::PathBuf {
    paths.providers_path()
}

impl ProvidersStore {
    /// Construye un store con los valores por defecto y variables de entorno.
    pub fn with_defaults() -> Self {
        let mut providers = BTreeMap::new();
        let model_env = env_nonempty("KITSUNE_MODEL");
        for defaults in provider_defaults() {
            let mut config = ProviderConfig {
                base_url: defaults.base_url.to_string(),
                model: defaults.model.to_string(),
                ..ProviderConfig::default()
            };
            if let Some(env_base) = env_nonempty(defaults.base_env) {
                config.base_url = env_base;
            }
            if defaults.id == "nvidia" {
                if let Some(env_base) = env_nonempty("OPENAI_BASE_URL") {
                    if env_nonempty("NVIDIA_BASE_URL").is_none() {
                        config.base_url = env_base;
                    }
                }
            }
            providers.insert(defaults.id.to_string(), config);
        }
        let mut store = Self {
            active_provider: String::new(),
            active_model: String::new(),
            thinking: ThinkingEffort::Off,
            providers,
            subagent_provider: String::new(),
            subagent_model: String::new(),
            pod_enabled: true,
            agent_behavior: AgentBehavior::Balanced,
        };
        if let Some(pref) = env_nonempty("KITSUNE_PROVIDER") {
            store.active_provider = normalize_provider_id(&pref).to_string();
        }
        if store.active_provider.is_empty() {
            let first = PROVIDER_IDS
                .iter()
                .copied()
                .find(|id| store.is_configured(id));
            store.active_provider = first.unwrap_or("local").to_string();
        }
        if store.active_provider != "local" && !store.is_configured(&store.active_provider) {
            let first = PROVIDER_IDS
                .iter()
                .copied()
                .find(|id| store.is_configured(id));
            store.active_provider = first.unwrap_or("local").to_string();
        }
        if let Some(model) = model_env {
            store.active_model = model.clone();
            if store.active_provider != "local" {
                if let Some(config) = store.providers.get_mut(&store.active_provider) {
                    config.model = model;
                }
            }
        } else if store.active_provider != "local" {
            store.active_model = store.effective_model(&store.active_provider);
        } else {
            store.active_model = "echo".to_string();
        }
        store
    }

    /// Carga `providers.json` y lo completa con valores por defecto/entorno.
    pub fn load(paths: &Paths) -> Self {
        let raw = std::fs::read_to_string(providers_path(paths)).ok();
        let mut store = raw
            .as_deref()
            .and_then(|text| serde_json::from_str::<ProvidersStore>(text).ok())
            .unwrap_or_else(Self::with_defaults);
        // Completa proveedores ausentes o campos vacíos sin perder lo guardado.
        let defaults = Self::with_defaults();
        for (id, default_config) in &defaults.providers {
            let entry = store.providers.entry(id.clone()).or_default();
            if entry.base_url.trim().is_empty() {
                entry.base_url = default_config.base_url.clone();
            }
            if entry.model.trim().is_empty() {
                entry.model = default_config.model.clone();
            }
        }
        if store.active_provider.trim().is_empty() {
            store.active_provider = defaults.active_provider.clone();
        }
        if store.active_provider == "local" {
            if let Some(first) = PROVIDER_IDS
                .iter()
                .copied()
                .find(|id| store.is_configured(id))
            {
                store.active_provider = first.to_string();
            }
        }
        if store.active_provider != "local" && !store.is_configured(&store.active_provider) {
            if let Some(first) = PROVIDER_IDS
                .iter()
                .copied()
                .find(|id| store.is_configured(id))
            {
                store.active_provider = first.to_string();
            } else {
                store.active_provider = "local".to_string();
            }
        }
        if store.active_model.trim().is_empty() {
            store.active_model = if store.active_provider == "local" {
                "echo".to_string()
            } else {
                store.effective_model(&store.active_provider)
            };
        }
        store
    }

    /// Guarda el store en `KITSUNE_HOME/providers.json` con permisos restringidos.
    pub fn save(&self, paths: &Paths) -> std::io::Result<()> {
        std::fs::create_dir_all(&paths.home)?;
        let target = providers_path(paths);
        let text = serde_json::to_string_pretty(self)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
        let temp = unique_temp_path(&target);
        let written = std::fs::write(&temp, text.as_bytes());
        if let Err(error) = written {
            let _ = std::fs::remove_file(&temp);
            return Err(error);
        }
        restrict_permissions(&temp);
        if std::fs::rename(&temp, &target).is_err() {
            let fallback = std::fs::write(&target, text.as_bytes());
            let _ = std::fs::remove_file(&temp);
            fallback?;
        }
        restrict_permissions(&target);
        Ok(())
    }

    /// API Key efectiva: primero la guardada, luego la variable de entorno.
    pub fn effective_api_key(&self, provider: &str) -> String {
        let id = normalize_provider_id(provider);
        let saved = self
            .providers
            .get(id)
            .map(|config| config.api_key.trim())
            .unwrap_or("");
        if !saved.is_empty() {
            return saved.to_string();
        }
        let key_env = defaults_for(id).map(|d| d.key_env).unwrap_or("");
        if key_env == "CUSTOM_API_KEY" {
            env_nonempty("CUSTOM_API_KEY")
                .or_else(|| env_nonempty("OPENAI_API_KEY"))
                .unwrap_or_default()
        } else if key_env == "NVIDIA_API_KEY" {
            env_nonempty("NVIDIA_API_KEY").unwrap_or_default()
        } else if id == "opencode-go" {
            env_nonempty("OPENCODE_GO_API_KEY")
                .or_else(|| env_nonempty("OPENCODE_API_KEY"))
                .unwrap_or_default()
        } else {
            env_nonempty(key_env).unwrap_or_default()
        }
    }

    /// Base URL efectiva: guardada, entorno o la oficial por defecto.
    pub fn effective_base_url(&self, provider: &str) -> String {
        let id = normalize_provider_id(provider);
        let saved = self
            .providers
            .get(id)
            .map(|config| config.base_url.trim())
            .unwrap_or("");
        if !saved.is_empty() {
            return saved.trim_end_matches('/').to_string();
        }
        let Some(defaults) = defaults_for(id) else {
            return String::new();
        };
        env_nonempty(defaults.base_env)
            .unwrap_or_else(|| defaults.base_url.to_string())
            .trim_end_matches('/')
            .to_string()
    }

    /// Elección explícita de modelo para subagentes: `(proveedor, modelo)`.
    /// `None` significa heredar del modelo activo.
    pub fn subagent_choice(&self) -> Option<(String, String)> {
        let provider = self.subagent_provider.trim();
        let model = self.subagent_model.trim();
        if provider.is_empty() || model.is_empty() {
            None
        } else {
            Some((provider.to_string(), model.to_string()))
        }
    }

    /// Fija un modelo propio para los subagentes (vacíos = heredar).
    pub fn set_subagent_model(&mut self, provider: &str, model: &str) {
        self.subagent_provider = provider.trim().to_string();
        self.subagent_model = model.trim().to_string();
    }

    /// Vuelve a hacer que los subagentes hereden del modelo activo.
    pub fn clear_subagent_model(&mut self) {
        self.subagent_provider.clear();
        self.subagent_model.clear();
    }

    /// Modelo efectivo: override, guardado, `KITSUNE_MODEL` o el por defecto.
    pub fn effective_model(&self, provider: &str) -> String {
        let id = normalize_provider_id(provider);
        let saved = self
            .providers
            .get(id)
            .map(|config| config.model.trim())
            .unwrap_or("");
        if !saved.is_empty() {
            return saved.to_string();
        }
        if let Some(model) = env_nonempty("KITSUNE_MODEL") {
            return model;
        }
        defaults_for(id)
            .map(|d| d.model.to_string())
            .unwrap_or_default()
    }

    /// ¿El proveedor tiene credencial utilizable? Los endpoints locales
    /// (Ollama, LM Studio, Custom local) funcionan sin API Key.
    pub fn is_configured(&self, provider: &str) -> bool {
        let id = normalize_provider_id(provider);
        if matches!(id, "custom" | "ollama" | "lmstudio") {
            let base = self.effective_base_url(id);
            return !self.effective_api_key(id).is_empty() || is_local_endpoint(&base);
        }
        !self.effective_api_key(id).is_empty()
    }

    /// Guarda la API Key y/o Base URL de un proveedor.
    pub fn set_provider_credentials(
        &mut self,
        provider: &str,
        api_key: Option<&str>,
        base_url: Option<&str>,
    ) {
        let id = normalize_provider_id(provider);
        let entry = self.providers.entry(id.to_string()).or_default();
        if let Some(key) = api_key {
            let trimmed = key.trim();
            if !trimmed.is_empty() {
                entry.api_key = trimmed.to_string();
            }
        }
        if let Some(base) = base_url {
            let trimmed = base.trim();
            if !trimmed.is_empty() {
                entry.base_url = trimmed.to_string();
            }
        }
        if entry.base_url.trim().is_empty() {
            if let Some(defaults) = defaults_for(id) {
                entry.base_url = defaults.base_url.to_string();
            }
        }
        if entry.model.trim().is_empty() {
            if let Some(defaults) = defaults_for(id) {
                entry.model = defaults.model.to_string();
            }
        }
    }
}

/// Ruta temporal única junto al archivo destino (evita colisiones entre
/// procesos o hilos que guarden a la vez).
pub(crate) fn unique_temp_path(target: &Path) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let stamp = NEXT.fetch_add(1, Ordering::Relaxed);
    let name = target
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("archivo");
    target.with_file_name(format!(".{name}.{}.{}.tmp", std::process::id(), stamp))
}

/// ¿La Base URL apunta a un host local (loopback) y no a un dominio que solo
/// contiene el texto `127.0.0.1`/`localhost` en su nombre?
pub fn is_local_endpoint(base: &str) -> bool {
    let trimmed = base.trim();
    let without_scheme = trimmed
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(trimmed);
    let authority = without_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .trim();
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, host)| host)
        .unwrap_or(authority);
    let host = if host_port.starts_with('[') {
        match host_port.find(']') {
            Some(end) => &host_port[..=end],
            None => host_port,
        }
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    matches!(
        host.as_str(),
        "127.0.0.1" | "localhost" | "0.0.0.0" | "[::1]" | "::1"
    ) || host.ends_with(".localhost")
}

/// Restringe el acceso al archivo de credenciales al usuario actual.
pub fn restrict_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(windows)]
    {
        use std::process::Stdio;
        if let Ok(user) = std::env::var("USERNAME") {
            let user = user.trim();
            if !user.is_empty() && std::env::var("KITSUNE_SKIP_ACL").is_err() {
                let grant = format!("{user}:F");
                let _ = std::process::Command::new("icacls")
                    .arg(path)
                    .args(["/inheritance:r", "/grant:r"])
                    .arg(&grant)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
    }
}

/// Extrae IDs de modelo desde una respuesta `/models` (OpenAI, Anthropic y
/// variantes como `{ "models": [...] }` o listas simples).
pub fn parse_models_response(value: &serde_json::Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |id: &str| {
        let trimmed = id.trim();
        if !trimmed.is_empty() && !out.iter().any(|item| item == trimmed) {
            out.push(trimmed.to_string());
        }
    };
    let arrays = [
        value.get("data").and_then(|v| v.as_array()),
        value.get("models").and_then(|v| v.as_array()),
        value.as_array(),
    ];
    for array in arrays.into_iter().flatten() {
        for item in array {
            if let Some(text) = item.as_str() {
                push(text);
                continue;
            }
            if let Some(id) = item
                .get("id")
                .or_else(|| item.get("name"))
                .or_else(|| item.get("model"))
                .and_then(|v| v.as_str())
            {
                push(id);
            }
        }
    }
    out
}

/// Prueba de conexión con latencia real (ms), sin gastar tokens de chat.
fn validate_probe_config(
    id: &str,
    label: &str,
    base_url: &str,
    api_key: &str,
) -> Result<(), String> {
    let local_optional = matches!(id, "custom" | "ollama" | "lmstudio");
    if base_url.trim().is_empty() {
        return Err(format!("Configura una Base URL para {label}"));
    }
    if !local_optional && api_key.trim().is_empty() {
        return Err(format!("Falta la API Key de {label}"));
    }
    Ok(())
}

pub fn probe_connection(
    provider: &str,
    base_url: &str,
    api_key: &str,
) -> Result<(String, u64), String> {
    let id = normalize_provider_id(provider);
    let label = defaults_for(id)
        .map(|d| d.name.to_string())
        .unwrap_or_else(|| id.to_string());
    validate_probe_config(id, &label, base_url, api_key)?;
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|error| format!("No se pudo crear el cliente HTTP: {error}"))?;
    let base = base_url.trim_end_matches('/');
    let url = if id == "anthropic" {
        format!("{base}/v1/models?limit=1")
    } else {
        format!("{base}/models")
    };
    let mut request = client.get(&url);
    request = if id == "anthropic" {
        request
            .header("x-api-key", api_key)
            .header("anthropic-version", "2023-06-01")
    } else if !api_key.trim().is_empty() {
        request.bearer_auth(api_key)
    } else {
        request
    };
    let started = Instant::now();
    let response = request
        .send()
        .map_err(|error| format!("{label} no responde: {error}"))?;
    let latency_ms = started.elapsed().as_millis() as u64;
    let status = response.status();
    let body = response.text().unwrap_or_default();
    if !status.is_success() {
        let snippet: String = body.chars().take(140).collect();
        return Err(format!(
            "{label} respondió HTTP {} ({} ms): {}",
            status.as_u16(),
            latency_ms,
            snippet.trim()
        ));
    }
    let count = serde_json::from_str::<serde_json::Value>(&body)
        .map(|value| parse_models_response(&value).len())
        .unwrap_or(0);
    let suffix = if count > 0 {
        format!(" · {count} modelos")
    } else {
        String::new()
    };
    Ok((
        format!(
            "{label} conectado · HTTP {} · {} ms{}",
            status.as_u16(),
            latency_ms,
            suffix
        ),
        latency_ms,
    ))
}

/// Rutas candidatas de credenciales de OpenCode (`auth.json`).
pub fn opencode_auth_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(explicit) = std::env::var("OPENCODE_AUTH") {
        if !explicit.trim().is_empty() {
            out.push(PathBuf::from(explicit.trim()));
        }
    }
    if let Ok(home) = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")) {
        if !home.trim().is_empty() {
            let root = PathBuf::from(&home);
            out.push(
                root.join(".local")
                    .join("share")
                    .join("opencode")
                    .join("auth.json"),
            );
            out.push(root.join(".config").join("opencode").join("auth.json"));
        }
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        if !local.trim().is_empty() {
            out.push(PathBuf::from(local).join("opencode").join("auth.json"));
        }
    }
    if let Ok(appdata) = std::env::var("APPDATA") {
        if !appdata.trim().is_empty() {
            out.push(PathBuf::from(appdata).join("opencode").join("auth.json"));
        }
    }
    out
}

/// Rutas candidatas de configuración de OpenCode (`opencode.json`/`.jsonc`).
pub fn opencode_config_candidates(workspace: Option<&Path>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(explicit) = std::env::var("OPENCODE_CONFIG") {
        if !explicit.trim().is_empty() {
            out.push(PathBuf::from(explicit.trim()));
        }
    }
    if let Ok(home) = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")) {
        if !home.trim().is_empty() {
            for name in ["opencode.json", "opencode.jsonc"] {
                out.push(
                    PathBuf::from(&home)
                        .join(".config")
                        .join("opencode")
                        .join(name),
                );
            }
        }
    }
    for env_key in ["APPDATA", "LOCALAPPDATA"] {
        if let Ok(dir) = std::env::var(env_key) {
            if !dir.trim().is_empty() {
                for name in ["opencode.json", "opencode.jsonc"] {
                    out.push(PathBuf::from(&dir).join("opencode").join(name));
                }
            }
        }
    }
    if let Some(root) = workspace {
        for name in ["opencode.json", "opencode.jsonc", ".opencode/opencode.json"] {
            out.push(root.join(name));
        }
    }
    out
}

/// Quita comentarios `//`, `/* */` y comas finales de un JSONC (respeta las
/// cadenas), para poder leer `opencode.jsonc`.
pub fn strip_jsonc(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut index = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    while index < chars.len() {
        let current = chars[index];
        if in_string {
            out.push(current);
            if escaped {
                escaped = false;
            } else if current == '\\' {
                escaped = true;
            } else if current == '"' {
                in_string = false;
            }
            index += 1;
            continue;
        }
        if current == '"' {
            in_string = true;
            out.push(current);
            index += 1;
            continue;
        }
        if current == '/' && index + 1 < chars.len() && chars[index + 1] == '/' {
            index += 2;
            while index < chars.len() && chars[index] != '\n' {
                index += 1;
            }
            continue;
        }
        if current == '/' && index + 1 < chars.len() && chars[index + 1] == '*' {
            index += 2;
            while index + 1 < chars.len() && !(chars[index] == '*' && chars[index + 1] == '/') {
                index += 1;
            }
            index = (index + 2).min(chars.len());
            continue;
        }
        out.push(current);
        index += 1;
    }
    // Comas finales antes de `}` o `]`.
    let source: Vec<char> = out.chars().collect();
    let mut cleaned = String::with_capacity(out.len());
    let mut in_string = false;
    let mut escaped = false;
    for (index, &current) in source.iter().enumerate() {
        if in_string {
            cleaned.push(current);
            if escaped {
                escaped = false;
            } else if current == '\\' {
                escaped = true;
            } else if current == '"' {
                in_string = false;
            }
            continue;
        }
        if current == '"' {
            in_string = true;
            cleaned.push(current);
            continue;
        }
        if current == ',' {
            let mut look = index + 1;
            while look < source.len() && source[look].is_whitespace() {
                look += 1;
            }
            if look < source.len() && matches!(source[look], '}' | ']') {
                continue;
            }
        }
        cleaned.push(current);
    }
    cleaned
}

fn credential_from_entry(entry: &serde_json::Value) -> Option<String> {
    for key in ["key", "apiKey", "api_key", "token"] {
        if let Some(text) = entry.get(key).and_then(|value| value.as_str()) {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn base_url_from_entry(entry: &serde_json::Value) -> Option<String> {
    for field in ["baseURL", "baseUrl", "base_url"] {
        if let Some(text) = entry.get(field).and_then(|value| value.as_str()) {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn import_from_sources(
    store: &mut ProvidersStore,
    auth_paths: &[PathBuf],
    config_paths: &[PathBuf],
) -> Vec<String> {
    let mut imported = Vec::new();
    for id in ["opencode", "opencode-go"] {
        if !store.effective_api_key(id).is_empty() {
            continue;
        }
        let mut key: Option<String> = None;
        let mut base_url: Option<String> = None;
        for path in auth_paths {
            let Some(raw) = std::fs::read_to_string(path).ok() else {
                continue;
            };
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&strip_jsonc(&raw)) else {
                continue;
            };
            if let Some(entry) = value.get(id) {
                if key.is_none() {
                    key = credential_from_entry(entry);
                }
                if base_url.is_none() {
                    base_url = base_url_from_entry(entry);
                }
            }
        }
        for path in config_paths {
            let Some(raw) = std::fs::read_to_string(path).ok() else {
                continue;
            };
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&strip_jsonc(&raw)) else {
                continue;
            };
            for container in ["provider", "providers"] {
                let Some(entry) = value.get(container).and_then(|map| map.get(id)) else {
                    continue;
                };
                let options = entry.get("options").unwrap_or(entry);
                if key.is_none() {
                    key = credential_from_entry(options);
                }
                if base_url.is_none() {
                    base_url = base_url_from_entry(options);
                }
            }
        }
        if key.is_none() && base_url.is_none() {
            continue;
        }
        store.set_provider_credentials(id, key.as_deref(), base_url.as_deref());
        imported.push(id.to_string());
    }
    imported
}

/// Importa credenciales de OpenCode (`auth.json` y `opencode.json[c]`) a los
/// proveedores `opencode` (Zen) y `opencode-go` que aún no tengan clave.
pub fn import_opencode_credentials(store: &mut ProvidersStore) -> Vec<String> {
    let auth = opencode_auth_candidates();
    let config = opencode_config_candidates(None);
    import_from_sources(store, &auth, &config)
}

/// Como `import_opencode_credentials`, cargando y guardando `providers.json`.
pub fn import_opencode_credentials_at(paths: &Paths) -> Vec<String> {
    let mut store = ProvidersStore::load(paths);
    let imported = import_opencode_credentials(&mut store);
    if !imported.is_empty() {
        let _ = store.save(paths);
    }
    imported
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proveedores_opencode_zen_y_go_con_importacion_de_credenciales() {
        assert_eq!(normalize_provider_id("opencode-zen"), "opencode");
        assert_eq!(normalize_provider_id("zen"), "opencode");
        assert_eq!(normalize_provider_id("opencode_go"), "opencode-go");
        let zen = defaults_for("opencode").unwrap();
        assert_eq!(zen.base_url, "https://opencode.ai/inference/openai/v1");
        assert_eq!(zen.key_env, "OPENCODE_API_KEY");
        let go = defaults_for("opencode-go").unwrap();
        assert_eq!(go.base_url, "https://opencode.ai/inference/go/openai/v1");
        assert!(PROVIDER_IDS.contains(&"opencode"));
        assert!(PROVIDER_IDS.contains(&"opencode-go"));

        let dir = std::env::temp_dir().join(format!(
            "kitsune-opencode-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let auth = dir.join("auth.json");
        std::fs::write(
            &auth,
            r#"{"opencode-go":{"type":"api","key":"sk-go-secreta"}}"#,
        )
        .unwrap();
        let config = dir.join("opencode.jsonc");
        std::fs::write(
            &config,
            "{\n  // comentario\n  \"provider\": {\n    \"opencode\": {\n      \"options\": {\"apiKey\": \"sk-zen-secreta\", \"baseURL\": \"https://opencode.ai/inference/openai/v1\",},\n    },\n  },\n}",
        )
        .unwrap();
        let mut store = ProvidersStore::default();
        let imported = import_from_sources(
            &mut store,
            std::slice::from_ref(&auth),
            std::slice::from_ref(&config),
        );
        assert_eq!(
            imported,
            vec!["opencode".to_string(), "opencode-go".to_string()]
        );
        assert_eq!(store.effective_api_key("opencode"), "sk-zen-secreta");
        assert_eq!(store.effective_api_key("opencode-go"), "sk-go-secreta");
        // No sobrescribe una clave ya guardada.
        let mut configured = ProvidersStore::default();
        configured.set_provider_credentials("opencode", Some("sk-propia"), None);
        let imported = import_from_sources(&mut configured, &[auth], &[config]);
        assert_eq!(imported, vec!["opencode-go".to_string()]);
        assert_eq!(configured.effective_api_key("opencode"), "sk-propia");
        assert_eq!(
            strip_jsonc("{\"a\": \"// no es comentario\", // sí\n}"),
            "{\"a\": \"// no es comentario\" \n}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn esfuerzo_de_razonamiento_ida_y_vuelta() {
        for effort in [
            ThinkingEffort::Off,
            ThinkingEffort::Low,
            ThinkingEffort::Medium,
            ThinkingEffort::High,
            ThinkingEffort::XHigh,
        ] {
            assert_eq!(ThinkingEffort::parse(effort.as_str()), effort);
            assert_eq!(ThinkingEffort::from_level(effort.level()), effort);
        }
        assert_eq!(ThinkingEffort::parse("alto"), ThinkingEffort::High);
        assert_eq!(ThinkingEffort::parse("máximo"), ThinkingEffort::XHigh);
        assert_eq!(ThinkingEffort::Off.api_effort(), None);
        assert_eq!(ThinkingEffort::High.api_effort(), Some("high"));
        assert_eq!(ThinkingEffort::Medium.anthropic_budget(), Some(4096));
    }

    #[test]
    fn comportamiento_del_agente_se_guarda_y_por_defecto_es_equilibrado() {
        let store = ProvidersStore::default();
        assert_eq!(store.agent_behavior, AgentBehavior::Balanced);
        let from_json: ProvidersStore = serde_json::from_str("{}").unwrap();
        assert_eq!(from_json.agent_behavior, AgentBehavior::Balanced);
        assert!(from_json.pod_enabled);
        let raw = serde_json::to_string(&ProvidersStore {
            agent_behavior: AgentBehavior::Thorough,
            ..ProvidersStore::default()
        })
        .unwrap();
        let back: ProvidersStore = serde_json::from_str(&raw).unwrap();
        assert_eq!(back.agent_behavior, AgentBehavior::Thorough);
        assert!(raw.contains("\"agent_behavior\":\"thorough\""));
    }

    #[test]
    fn parsea_listas_de_modelos_openai_y_anthropic() {
        let openai =
            serde_json::json!({"data":[{"id":"gpt-4o"},{"id":"gpt-4o-mini"},{"id":"gpt-4o"}]});
        assert_eq!(
            parse_models_response(&openai),
            vec!["gpt-4o".to_string(), "gpt-4o-mini".to_string()]
        );
        let anthropic =
            serde_json::json!({"data":[{"id":"claude-sonnet-4"}],"models":[{"name":"otro"}]});
        assert_eq!(
            parse_models_response(&anthropic),
            vec!["claude-sonnet-4".to_string(), "otro".to_string()]
        );
    }

    #[test]
    fn store_guarda_y_carga_credenciales_en_kitsune_home() {
        let mut root = std::env::temp_dir();
        root.push(format!(
            "kitsune-providers-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let paths = Paths::from_home(&root);
        let mut store = ProvidersStore::with_defaults();
        store.set_provider_credentials("openai", Some("sk-prueba"), Some("https://proxy.test/v1"));
        store
            .providers
            .get_mut("openai")
            .expect("proveedor openai")
            .model = "o3".to_string();
        store.active_provider = "openai".into();
        store.active_model = "o3".into();
        store.thinking = ThinkingEffort::High;
        store.set_subagent_model("anthropic", "claude-sonnet-4");
        store.save(&paths).unwrap();
        assert!(paths.providers_path().is_file());
        let loaded = ProvidersStore::load(&paths);
        assert_eq!(loaded.effective_api_key("openai"), "sk-prueba");
        assert_eq!(loaded.effective_base_url("openai"), "https://proxy.test/v1");
        assert_eq!(loaded.effective_model("openai"), "o3");
        assert_eq!(loaded.thinking, ThinkingEffort::High);
        assert_eq!(loaded.active_provider, "openai");
        assert_eq!(loaded.active_model, "o3");
        assert_eq!(
            loaded.subagent_choice(),
            Some(("anthropic".to_string(), "claude-sonnet-4".to_string()))
        );
        let mut heredado = loaded.clone();
        heredado.clear_subagent_model();
        assert_eq!(heredado.subagent_choice(), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn custom_local_funciona_sin_clave() {
        let mut store = ProvidersStore::with_defaults();
        store.set_provider_credentials("custom", None, Some("http://127.0.0.1:11434/v1"));
        assert!(store.is_configured("custom"));
    }

    #[test]
    fn detecta_host_local_sin_confundir_dominios_parecidos() {
        assert!(is_local_endpoint("http://127.0.0.1:11434/v1"));
        assert!(is_local_endpoint("http://localhost:1234/v1"));
        assert!(is_local_endpoint("http://[::1]:8080/v1"));
        assert!(is_local_endpoint("http://0.0.0.0:8000"));
        assert!(is_local_endpoint("http://api.localhost/v1"));
        assert!(!is_local_endpoint("http://127.0.0.1.evil.example/v1"));
        assert!(!is_local_endpoint("https://localhost.evil.example/v1"));
        assert!(!is_local_endpoint("https://example.com/127.0.0.1/v1"));
        assert!(!is_local_endpoint(""));
        let mut store = ProvidersStore::with_defaults();
        store.set_provider_credentials("custom", None, Some("http://127.0.0.1.evil.example/v1"));
        assert!(!store.is_configured("custom"));
    }

    #[test]
    fn sondeo_permite_proveedores_locales_sin_clave() {
        assert!(validate_probe_config("ollama", "Ollama", "http://127.0.0.1:11434/v1", "").is_ok());
        assert!(
            validate_probe_config("lmstudio", "LM Studio", "http://127.0.0.1:1234/v1", "").is_ok()
        );
        assert!(validate_probe_config("custom", "Custom", "http://127.0.0.1:8000/v1", "").is_ok());
        assert!(
            validate_probe_config("openai", "OpenAI", "https://api.openai.com/v1", "").is_err()
        );
        assert!(
            validate_probe_config("openai", "OpenAI", "https://api.openai.com/v1", "sk-x").is_ok()
        );
        assert!(validate_probe_config("custom", "Custom", "  ", "sk-x").is_err());
    }

    #[test]
    fn save_usa_temporal_unico_y_no_deja_residuos() {
        let mut root = std::env::temp_dir();
        root.push(format!(
            "kitsune-providers-tmp-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let paths = Paths::from_home(&root);
        let store = ProvidersStore::with_defaults();
        store.save(&paths).unwrap();
        store.save(&paths).unwrap();
        assert!(paths.providers_path().is_file());
        let leftovers: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "quedaron temporales: {leftovers:?}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
