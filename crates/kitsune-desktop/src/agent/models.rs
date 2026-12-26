//! Catálogo de modelos/proveedores, resolución de credenciales y cálculo de coste.

use std::env;

use crate::agent::events::ProviderCredential;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderKind {
    /// Solo pruebas internas; nunca se ofrece en el catálogo.
    Mock,
    OpenAiCompatible,
    Anthropic,
    /// Motor local gratuito embebido (llama.cpp + GGUF), sin API key.
    LocalFree,
}

/// Identificador estable del modelo local gratuito (sin versión en el nombre).
pub const LOCAL_MODEL_ID: &str = "kitsune-0.8b";
/// Etiqueta visible sin versión conocida del modelo local gratuito (marca propia de Kitsune).
/// Al cargar el GGUF el estado la actualiza con el SemVer real de `version.json`.
pub const LOCAL_MODEL_DISPLAY: &str = "Kitsune 0.8B";
/// Host local gratuito (motor embebido) que sirve al modelo Kitsune 0.8B.
pub const LOCAL_PROVIDER_LABEL: &str = "Kitsune Power";
/// Clave virtual del proveedor local para listas de desactivados.
pub const LOCAL_KEY_ENV: &str = "KITSUNE_LOCAL_FREE";

#[derive(Clone, Debug)]
pub struct ModelSpec {
    /// Identificador enviado a la API.
    pub id: String,
    /// Etiqueta visible en el selector de la UI.
    pub display: String,
    pub provider_label: String,
    pub kind: ProviderKind,
    pub key_env: &'static str,
    pub base_url_env: &'static str,
    pub default_base_url: String,
    pub context_window: u64,
    pub max_output: u32,
    pub input_per_m: f64,
    pub output_per_m: f64,
    pub cache_read_mult: f64,
    pub cache_write_mult: f64,
    /// El modelo soporta razonamiento extendido (thinking / reasoning_effort).
    pub reasoning: bool,
    /// El modelo acepta imágenes en la entrada.
    pub vision: bool,
    /// El modelo acepta vídeo en la entrada.
    pub video: bool,
    /// El modelo soporta llamadas a herramientas (function calling).
    pub tool_call: bool,
    /// Niveles de esfuerzo de razonamiento publicados por models.dev.
    pub reasoning_efforts: Vec<String>,
}

impl ModelSpec {
    pub fn supports_reasoning(&self) -> bool {
        self.reasoning
    }

    /// Niveles de esfuerzo de razonamiento que el modelo publica en sus
    /// metadatos (models.dev / caché local), normalizados y sin duplicados.
    /// Si el modelo razona pero no publica niveles concretos, el harness no
    /// inventa `low/medium/high`: ofrece el interruptor On/Off.
    pub fn available_reasoning_efforts(&self) -> Vec<String> {
        if !self.reasoning {
            return Vec::new();
        }
        let mut efforts: Vec<String> = Vec::new();
        for effort in &self.reasoning_efforts {
            let normalized = effort.trim().to_ascii_lowercase();
            if !normalized.is_empty() && !efforts.contains(&normalized) {
                efforts.push(normalized);
            }
        }
        if efforts.is_empty() {
            // Kitsune Power y modelos sin niveles publicados: On/Off.
            vec!["on".to_string(), "off".to_string()]
        } else {
            efforts
        }
    }

    /// Opciones que ofrece la UI: exactamente las que soporta el modelo.
    /// Kitsune Power (y modelos sin niveles publicados) usan On/Off; el resto
    /// muestra solo los niveles publicados por el proveedor/models.dev.
    pub fn reasoning_options(&self) -> Vec<String> {
        self.available_reasoning_efforts()
    }

    /// ¿El modelo usa el interruptor simple On/Off en vez de niveles de esfuerzo?
    pub fn reasoning_is_toggle(&self) -> bool {
        if !self.reasoning {
            return false;
        }
        if self.is_local() {
            return true;
        }
        !self
            .reasoning_efforts
            .iter()
            .any(|effort| !effort.trim().is_empty())
    }

    /// Resuelve el esfuerzo de razonamiento al vocabulario que soporta el
    /// modelo: con interruptor, cualquier nivel o `auto` equivale a `on` y
    /// `none` a `off`; con niveles publicados, los no soportados caen a un
    /// alias o al nivel por defecto del modelo (medium > high > primero).
    pub fn resolve_reasoning_effort(&self, raw: &str) -> String {
        let normalized = raw.trim().to_ascii_lowercase();
        let normalized = match normalized.as_str() {
            "auto" | "on" | "off" | "low" | "medium" | "high" | "max" | "minimal" | "xhigh"
            | "none" => normalized,
            _ => "auto".to_string(),
        };
        if !self.reasoning {
            return normalized;
        }
        if self.reasoning_is_toggle() {
            return if matches!(normalized.as_str(), "off" | "none") {
                "off".to_string()
            } else {
                "on".to_string()
            };
        }
        let options = self.reasoning_options();
        if options.is_empty() {
            return normalized;
        }
        if options.contains(&normalized) {
            return normalized;
        }
        let alias = match normalized.as_str() {
            "max" | "xhigh" => Some("high"),
            "minimal" => Some("low"),
            "off" | "none" => options
                .iter()
                .find(|option| option.as_str() == "none" || option.as_str() == "off")
                .map(String::as_str),
            "on" | "auto" => None,
            _ => None,
        };
        if let Some(level) = alias
            && options.iter().any(|option| option == level)
        {
            return level.to_string();
        }
        for preferred in ["medium", "high"] {
            if options.iter().any(|option| option == preferred) {
                return preferred.to_string();
            }
        }
        options[0].clone()
    }

    /// Esfuerzo que se envía al proveedor: `None` deja decidir al proveedor.
    /// En modelos con interruptor, piensa por defecto y solo se apaga con
    /// `off`/`none`. En modelos con niveles, solo se envía un nivel soportado.
    pub fn request_reasoning_effort(&self, raw: &str) -> Option<String> {
        if !self.reasoning {
            return None;
        }
        let resolved = self.resolve_reasoning_effort(raw);
        if self.reasoning_is_toggle() {
            return if resolved == "off" {
                Some("off".to_string())
            } else {
                None
            };
        }
        if resolved == "auto" {
            None
        } else {
            Some(resolved)
        }
    }

    pub fn supports_vision(&self) -> bool {
        self.vision
    }

    pub fn supports_video(&self) -> bool {
        self.video
    }

    pub fn supports_tools(&self) -> bool {
        self.tool_call
    }

    pub fn is_mock(&self) -> bool {
        self.kind == ProviderKind::Mock
    }

    pub fn is_anthropic(&self) -> bool {
        self.kind == ProviderKind::Anthropic
    }

    /// ¿Es el modelo local gratuito (llama.cpp + GGUF, sin API key ni nube)?
    pub fn is_local(&self) -> bool {
        self.kind == ProviderKind::LocalFree
    }

    /// Valor de la variable de entorno propia del proveedor (no vacío). Para
    /// OpenCode, `OPENCODE_GO_API_KEY` actúa como alias de `OPENCODE_API_KEY`.
    pub fn env_key_value(&self) -> Option<String> {
        if self.is_mock() || self.key_env.is_empty() {
            return None;
        }
        let read = |name: &str| {
            env::var(name)
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        read(self.key_env).or_else(|| {
            if self.key_env == "OPENCODE_API_KEY" {
                read("OPENCODE_GO_API_KEY")
            } else {
                None
            }
        })
    }

    /// ¿La variable de entorno propia del proveedor tiene una API key? El
    /// fallback genérico `KITSUNE_API_KEY` no activa proveedores de terceros.
    pub fn has_key(&self) -> bool {
        if self.is_mock() {
            return false;
        }
        self.env_key_value().is_some()
    }

    /// Búsqueda por términos: todos los términos separados por espacios deben
    /// aparecer (sin distinguir mayúsculas) en display, id, proveedor o variable.
    pub fn matches_query(&self, query: &str) -> bool {
        let query = query.trim().to_ascii_lowercase();
        if query.is_empty() {
            return true;
        }
        let haystack = format!(
            "{} {} {} {}",
            self.display, self.id, self.provider_label, self.key_env
        )
        .to_ascii_lowercase();
        query.split_whitespace().all(|term| haystack.contains(term))
    }

    /// Resuelve credenciales y endpoint con overrides de sesión (Ajustes) que
    /// tienen prioridad sobre las variables de entorno.
    pub fn resolve_with(
        &self,
        api_key_override: &str,
        base_url_override: &str,
    ) -> Result<ResolvedModel, String> {
        if self.kind == ProviderKind::Mock {
            return Ok(ResolvedModel {
                spec: self.clone(),
                api_key: String::new(),
                base_url: String::new(),
                mock: true,
            });
        }
        if self.kind == ProviderKind::LocalFree {
            // Cero configuración: no requiere API key ni endpoint; el motor local
            // descarga/carga el GGUF bajo demanda.
            return Ok(ResolvedModel {
                spec: self.clone(),
                api_key: String::new(),
                base_url: "kitsune-power://local".to_string(),
                mock: false,
            });
        }
        let override_key = api_key_override.trim();
        let api_key = if !override_key.is_empty() {
            override_key.to_string()
        } else {
            match self.env_key_value() {
                Some(key) => key,
                None => {
                    return Err(format!(
                        "Falta la API key para {} ({}). Exporta {} o introdúcela en Ajustes (Ctrl+,) → Proveedores.",
                        self.provider_label, self.display, self.key_env
                    ));
                }
            }
        };
        let override_url = base_url_override.trim().trim_end_matches('/');
        let base_url = if !override_url.is_empty() {
            override_url.to_string()
        } else {
            env::var(self.base_url_env)
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
                .or_else(|| {
                    if self.key_env == "KITSUNE_API_KEY" {
                        env::var("KITSUNE_BASE_URL")
                            .ok()
                            .map(|v| v.trim().to_string())
                            .filter(|v| !v.is_empty())
                    } else {
                        None
                    }
                })
                .unwrap_or_else(|| self.default_base_url.clone())
                .trim_end_matches('/')
                .to_string()
        };
        Ok(ResolvedModel {
            spec: self.clone(),
            api_key,
            base_url,
            mock: false,
        })
    }

    /// Coste estimado en USD para un consumo dado.
    pub fn cost_usd(&self, usage: &TokenUsage) -> f64 {
        if self.kind == ProviderKind::Mock {
            return 0.0;
        }
        let input_cost = usage.input_uncached_tokens as f64 * self.input_per_m
            + usage.cache_read_tokens as f64 * self.input_per_m * self.cache_read_mult
            + usage.cache_write_tokens as f64 * self.input_per_m * self.cache_write_mult;
        let output_cost = usage.completion_tokens as f64 * self.output_per_m;
        (input_cost + output_cost) / 1_000_000.0
    }
}

/// Resuelto modelo + credenciales + endpoint. `is_local()` identifica al
/// proveedor gratuito embebido (llama.cpp) para enrutar el streaming sin HTTP.
#[derive(Clone, Debug)]
pub struct ResolvedModel {
    pub spec: ModelSpec,
    pub api_key: String,
    pub base_url: String,
    /// Solo pruebas internas; nunca se ofrece en el catálogo.
    pub mock: bool,
}

impl ResolvedModel {
    pub fn is_local(&self) -> bool {
        self.spec.is_local()
    }
}

#[derive(Clone, Debug, Default)]
pub struct TokenUsage {
    /// Tokens de entrada facturables a precio completo (sin caché).
    pub input_uncached_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub completion_tokens: u64,
}

impl TokenUsage {
    pub fn total_input(&self) -> u64 {
        self.input_uncached_tokens + self.cache_read_tokens + self.cache_write_tokens
    }

    pub fn context_tokens(&self) -> u64 {
        self.total_input() + self.completion_tokens
    }
}

#[allow(clippy::too_many_arguments)]
fn spec(
    id: &str,
    display: &str,
    provider_label: &str,
    kind: ProviderKind,
    key_env: &'static str,
    base_url_env: &'static str,
    default_base_url: &str,
    context_window: u64,
    max_output: u32,
    input_per_m: f64,
    output_per_m: f64,
    cache_read_mult: f64,
    cache_write_mult: f64,
) -> ModelSpec {
    ModelSpec {
        id: id.to_string(),
        display: display.to_string(),
        provider_label: provider_label.to_string(),
        kind,
        key_env,
        base_url_env,
        default_base_url: default_base_url.to_string(),
        context_window,
        max_output,
        input_per_m,
        output_per_m,
        cache_read_mult,
        cache_write_mult,
        reasoning: false,
        vision: false,
        video: false,
        tool_call: true,
        reasoning_efforts: Vec::new(),
    }
}

/// Catálogo integrado + modelo personalizado vía `KITSUNE_MODEL`.
pub fn build_catalog() -> Vec<ModelSpec> {
    let mut models = vec![
        spec(
            "gpt-4o-mini",
            "GPT-4o mini",
            "OpenAI",
            ProviderKind::OpenAiCompatible,
            "OPENAI_API_KEY",
            "OPENAI_BASE_URL",
            "https://api.openai.com/v1",
            128_000,
            8_192,
            0.15,
            0.60,
            0.5,
            1.0,
        ),
        spec(
            "gpt-4o",
            "GPT-4o",
            "OpenAI",
            ProviderKind::OpenAiCompatible,
            "OPENAI_API_KEY",
            "OPENAI_BASE_URL",
            "https://api.openai.com/v1",
            128_000,
            8_192,
            2.50,
            10.00,
            0.5,
            1.0,
        ),
        spec(
            "claude-sonnet-4-5",
            "Claude Sonnet 4.5",
            "Anthropic",
            ProviderKind::Anthropic,
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_BASE_URL",
            "https://api.anthropic.com",
            200_000,
            8_192,
            3.00,
            15.00,
            0.1,
            1.25,
        ),
        spec(
            "claude-haiku-4-5",
            "Claude Haiku 4.5",
            "Anthropic",
            ProviderKind::Anthropic,
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_BASE_URL",
            "https://api.anthropic.com",
            200_000,
            8_192,
            1.00,
            5.00,
            0.1,
            1.25,
        ),
        spec(
            "nvidia/nemotron-3.5-lightning-30b-a3b",
            "Nemotron 3.5 Lightning",
            "NVIDIA NIM",
            ProviderKind::OpenAiCompatible,
            "NVIDIA_API_KEY",
            "NVIDIA_BASE_URL",
            "https://integrate.api.nvidia.com/v1",
            128_000,
            8_192,
            0.0,
            0.0,
            0.5,
            1.0,
        ),
        spec(
            "nvidia/nemotron-3.5-super-vl-120b-a12b",
            "Nemotron 3.5 Super VL 120B",
            "NVIDIA NIM",
            ProviderKind::OpenAiCompatible,
            "NVIDIA_API_KEY",
            "NVIDIA_BASE_URL",
            "https://integrate.api.nvidia.com/v1",
            128_000,
            8_192,
            0.0,
            0.0,
            0.5,
            1.0,
        ),
        spec(
            "openrouter/auto",
            "OpenRouter Auto",
            "OpenRouter",
            ProviderKind::OpenAiCompatible,
            "OPENROUTER_API_KEY",
            "OPENROUTER_BASE_URL",
            "https://openrouter.ai/api/v1",
            128_000,
            8_192,
            0.0,
            0.0,
            0.5,
            1.0,
        ),
    ];

    if let Ok(custom) = env::var("KITSUNE_MODEL") {
        let custom = custom.trim().to_string();
        if !custom.is_empty() && !models.iter().any(|m| m.id == custom) {
            let provider = env::var("KITSUNE_PROVIDER")
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            let is_anthropic = match provider.as_str() {
                "anthropic" => true,
                "openai" | "openai-compatible" | "openai_compatible" | "compatible" => false,
                _ => custom.to_ascii_lowercase().starts_with("claude"),
            };
            let window = env::var("KITSUNE_CONTEXT_TOKENS")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .filter(|v| *v >= 8_000)
                .unwrap_or(128_000);
            let input_price = env::var("KITSUNE_PRICE_INPUT")
                .ok()
                .and_then(|v| v.parse::<f64>().ok())
                .unwrap_or(0.0);
            let output_price = env::var("KITSUNE_PRICE_OUTPUT")
                .ok()
                .and_then(|v| v.parse::<f64>().ok())
                .unwrap_or(0.0);
            let custom_spec = if is_anthropic {
                spec(
                    &custom,
                    &custom,
                    "Anthropic (custom)",
                    ProviderKind::Anthropic,
                    "ANTHROPIC_API_KEY",
                    "ANTHROPIC_BASE_URL",
                    "https://api.anthropic.com",
                    window,
                    8_192,
                    input_price,
                    output_price,
                    0.1,
                    1.25,
                )
            } else {
                spec(
                    &custom,
                    &custom,
                    "OpenAI-compatible (custom)",
                    ProviderKind::OpenAiCompatible,
                    "KITSUNE_API_KEY",
                    "KITSUNE_BASE_URL",
                    "https://api.openai.com/v1",
                    window,
                    8_192,
                    input_price,
                    output_price,
                    0.5,
                    1.0,
                )
            };
            models.insert(0, custom_spec);
        }
    }
    // Proveedor local gratuito (cero configuración): Kitsune Power es el modelo
    // insignia del harness y queda fijado al inicio del catálogo.
    let mut local = spec(
        LOCAL_MODEL_ID,
        LOCAL_MODEL_DISPLAY,
        LOCAL_PROVIDER_LABEL,
        ProviderKind::LocalFree,
        LOCAL_KEY_ENV,
        "",
        "",
        8_192,
        4_096,
        0.0,
        0.0,
        1.0,
        1.0,
    );
    local.reasoning = true;
    models.insert(0, local);
    models
}

/// ¿El proveedor indicado está en la lista de desactivados? La comparación es
/// insensible a mayúsculas y acepta tanto la variable de entorno (`key_env`)
/// como la etiqueta visible (`provider_label`). Para OpenCode, cualquiera de
/// `OPENCODE_API_KEY` / `OPENCODE_GO_API_KEY` desactiva el proveedor.
pub fn provider_is_disabled(disabled_providers: &[String], key_env: &str, label: &str) -> bool {
    let key_env = key_env.trim();
    let label = label.trim();
    disabled_providers.iter().any(|entry| {
        let entry = entry.trim();
        if entry.is_empty() {
            return false;
        }
        let matches_env = !key_env.is_empty()
            && (entry.eq_ignore_ascii_case(key_env)
                || (key_env.eq_ignore_ascii_case("OPENCODE_API_KEY")
                    && entry.eq_ignore_ascii_case("OPENCODE_GO_API_KEY"))
                || (key_env.eq_ignore_ascii_case("OPENCODE_GO_API_KEY")
                    && entry.eq_ignore_ascii_case("OPENCODE_API_KEY")));
        let matches_label = !label.is_empty() && entry.eq_ignore_ascii_case(label);
        matches_env || matches_label
    })
}

/// ¿El proveedor de este modelo tiene API activa? Credencial específica del
/// proveedor en Ajustes/sesión o variable de entorno propia. `KITSUNE_API_KEY`
/// genérico y el override de sesión solo valen para el endpoint propio.
#[cfg(test)]
pub fn provider_is_active(
    model: &ModelSpec,
    creds: &[ProviderCredential],
    api_key_override: &str,
) -> bool {
    provider_is_active_with_disabled(model, creds, api_key_override, &[])
}

/// Como [`provider_is_active`], pero devuelve `false` si el proveedor del
/// modelo está desactivado por el usuario (aunque tenga credencial o variable
/// de entorno).
pub fn provider_is_active_with_disabled(
    model: &ModelSpec,
    creds: &[ProviderCredential],
    api_key_override: &str,
    disabled_providers: &[String],
) -> bool {
    if model.is_mock() {
        return false;
    }
    if model.is_local() {
        // El proveedor local gratuito no necesita API key; solo se desactiva si el
        // usuario lo añade explícitamente a la lista de proveedores desactivados.
        return !provider_is_disabled(disabled_providers, model.key_env, &model.provider_label);
    }
    if provider_is_disabled(disabled_providers, model.key_env, &model.provider_label) {
        return false;
    }
    let own_endpoint = model.key_env == "KITSUNE_API_KEY";
    let has_cred = creds.iter().any(|cred| {
        if cred.key.trim().is_empty() {
            return false;
        }
        if provider_is_disabled(disabled_providers, &cred.env, &cred.label) {
            return false;
        }
        (!cred.label.trim().is_empty() && cred.label == model.provider_label)
            || (!own_endpoint && cred.env == model.key_env)
            || (cred.env == "OPENCODE_GO_API_KEY" && model.key_env == "OPENCODE_API_KEY")
            || (own_endpoint && cred.env == "KITSUNE_API_KEY")
    });
    if has_cred {
        return true;
    }
    if own_endpoint && !api_key_override.trim().is_empty() {
        return true;
    }
    model.has_key()
}

/// Selecciona el índice del modelo inicial: `preferred` (CLI/env) → primer modelo
/// con clave de un proveedor externo → modelo local gratuito → primero del catálogo.
/// Así el Modo Gratuito Comunitario se activa solo cuando no hay nada configurado.
pub fn default_model_index(models: &[ModelSpec], preferred: Option<&str>) -> usize {
    if let Some(pref) = preferred
        && let Some(idx) = models
            .iter()
            .position(|m| m.id == pref || m.display == pref)
    {
        return idx;
    }
    if let Ok(env_model) = env::var("KITSUNE_MODEL") {
        let env_model = env_model.trim();
        if let Some(idx) = models.iter().position(|m| m.id == env_model) {
            return idx;
        }
    }
    // Kitsune Power es el modelo insignia del harness: se elige por defecto
    // mientras esté en el catálogo; el usuario puede cambiarlo cuando quiera.
    models
        .iter()
        .position(ModelSpec::is_local)
        .or_else(|| {
            models
                .iter()
                .position(|m| !m.is_local() && m.has_key() && !m.is_mock())
        })
        .unwrap_or(0)
}

/// Modelo mock interno para pruebas que ejercitan el streaming guionado.
#[cfg(test)]
pub fn test_mock_model() -> ModelSpec {
    spec(
        "kitsune-mock",
        "kitsune-mock · Test Mode",
        "Mock local",
        ProviderKind::Mock,
        "",
        "",
        "",
        128_000,
        4_096,
        0.0,
        0.0,
        0.0,
        0.0,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coste_con_cache() {
        let s = spec(
            "x",
            "x",
            "p",
            ProviderKind::Anthropic,
            "K",
            "B",
            "http://x",
            1000,
            100,
            3.0,
            15.0,
            0.1,
            1.25,
        );
        let usage = TokenUsage {
            input_uncached_tokens: 1_000_000,
            cache_read_tokens: 1_000_000,
            cache_write_tokens: 1_000_000,
            completion_tokens: 1_000_000,
        };
        // 3 + 0.3 + 3.75 + 15 = 22.05
        assert!((s.cost_usd(&usage) - 22.05).abs() < 1e-6);
    }

    #[test]
    fn resolve_with_override_prioriza_ajustes() {
        let s = spec(
            "x",
            "x",
            "Proveedor",
            ProviderKind::OpenAiCompatible,
            "KITSUNE_TEST_ENV_AUSENTE_KEY",
            "KITSUNE_TEST_ENV_AUSENTE_URL",
            "https://default.example/v1",
            128_000,
            4096,
            1.0,
            2.0,
            0.5,
            1.0,
        );
        assert!(s.resolve_with("", "").is_err(), "sin clave debe fallar");
        let resolved = s
            .resolve_with("sk-sesion", "https://override.example/v1/")
            .expect("override de sesión");
        assert_eq!(resolved.api_key, "sk-sesion");
        assert_eq!(resolved.base_url, "https://override.example/v1");
        assert!(!resolved.mock);
    }

    #[test]
    fn build_catalog_sin_mock_y_con_kitsune_power_primero() {
        let models = build_catalog();
        assert!(models.iter().all(|m| !m.is_mock()));
        assert_eq!(
            models.first().map(|m| m.id.as_str()),
            Some(LOCAL_MODEL_ID),
            "Kitsune Power debe quedar fijado primero en el catálogo"
        );
        assert_eq!(
            models.first().map(|m| m.provider_label.as_str()),
            Some(LOCAL_PROVIDER_LABEL)
        );
        assert!(models.iter().any(|m| m.id == "gpt-4o-mini"));
    }

    #[test]
    fn provider_is_active_exige_credencial_propia() {
        let strict = spec(
            "strict-model",
            "Strict",
            "Proveedor Estricto",
            ProviderKind::OpenAiCompatible,
            "KITSUNE_TEST_STRICT_KEY",
            "KITSUNE_TEST_STRICT_URL",
            "https://strict.example/v1",
            128_000,
            4096,
            0.0,
            0.0,
            0.5,
            1.0,
        );
        let generic = ProviderCredential {
            env: "KITSUNE_API_KEY".into(),
            label: "Endpoint propio".into(),
            key: "sk-generica".into(),
            base_url: String::new(),
        };
        // Una credencial genérica KITSUNE_API_KEY no activa proveedores ajenos.
        assert!(!provider_is_active(&strict, &[], ""));
        assert!(!provider_is_active(
            &strict,
            std::slice::from_ref(&generic),
            ""
        ));
        // El override de sesión solo vale para el endpoint propio.
        assert!(!provider_is_active(&strict, &[], "sk-override"));
        assert!(!provider_is_active(
            &strict,
            std::slice::from_ref(&generic),
            "sk-override"
        ));
        // Credencial con el label del proveedor o con su variable correcta sí activa.
        let by_label = ProviderCredential {
            env: "OPENAI_API_KEY".into(),
            label: "Proveedor Estricto".into(),
            key: "sk-label".into(),
            base_url: String::new(),
        };
        assert!(provider_is_active(&strict, &[by_label], ""));
        let by_env = ProviderCredential {
            env: "KITSUNE_TEST_STRICT_KEY".into(),
            label: "Otro".into(),
            key: "sk-env".into(),
            base_url: String::new(),
        };
        assert!(provider_is_active(&strict, &[by_env], ""));
        // Una credencial con key vacía no activa nada.
        let empty = ProviderCredential {
            env: "KITSUNE_TEST_STRICT_KEY".into(),
            label: "Proveedor Estricto".into(),
            key: "   ".into(),
            base_url: String::new(),
        };
        assert!(!provider_is_active(&strict, &[empty], ""));

        // Desactivar el proveedor lo desactiva aunque tenga credencial de sesión
        // o override (comparación por env o por etiqueta, sin distinguir caja).
        let disabled_by_env = vec!["kitsune_test_strict_key".to_string()];
        assert!(!provider_is_active_with_disabled(
            &strict,
            &[ProviderCredential {
                env: "KITSUNE_TEST_STRICT_KEY".into(),
                label: "Proveedor Estricto".into(),
                key: "sk-env".into(),
                base_url: String::new(),
            }],
            "",
            &disabled_by_env,
        ));
        let disabled_by_label = vec!["proveedor estricto".to_string()];
        assert!(!provider_is_active_with_disabled(
            &strict,
            &[ProviderCredential {
                env: "OPENAI_API_KEY".into(),
                label: "Proveedor Estricto".into(),
                key: "sk-label".into(),
                base_url: String::new(),
            }],
            "",
            &disabled_by_label,
        ));
        // El endpoint propio también se desactiva, incluso con override.
        let own = spec(
            "own-model",
            "Own",
            "Endpoint propio",
            ProviderKind::OpenAiCompatible,
            "KITSUNE_API_KEY",
            "KITSUNE_BASE_URL",
            "https://api.openai.com/v1",
            128_000,
            4096,
            0.0,
            0.0,
            0.5,
            1.0,
        );
        assert!(provider_is_active(&own, &[], "sk-x"));
        assert!(provider_is_active(&own, &[generic], ""));
        assert!(!provider_is_active_with_disabled(
            &own,
            &[],
            "sk-x",
            &["KITSUNE_API_KEY".to_string()],
        ));
    }

    #[test]
    fn matches_query_por_terminos_en_varios_campos() {
        let s = spec(
            "gpt-4o-mini",
            "GPT-4o mini",
            "OpenAI",
            ProviderKind::OpenAiCompatible,
            "OPENAI_API_KEY",
            "OPENAI_BASE_URL",
            "https://api.openai.com/v1",
            128_000,
            8192,
            0.15,
            0.6,
            0.5,
            1.0,
        );
        assert!(s.matches_query(""));
        assert!(s.matches_query("   "));
        assert!(s.matches_query("gpt"));
        assert!(s.matches_query("OPENAI mini"));
        assert!(s.matches_query("api_key"));
        assert!(!s.matches_query("anthropic"));
        assert!(!s.matches_query("gpt claude"));
    }

    #[test]
    fn capacidades_y_esfuerzos_de_razonamiento_por_defecto() {
        let mut s = spec(
            "x",
            "X",
            "Proveedor",
            ProviderKind::OpenAiCompatible,
            "K",
            "B",
            "https://example.invalid/v1",
            128_000,
            8_192,
            0.0,
            0.0,
            0.5,
            1.0,
        );
        assert!(!s.supports_reasoning());
        assert!(!s.supports_vision());
        assert!(!s.supports_video());
        assert!(s.supports_tools());
        assert!(s.available_reasoning_efforts().is_empty());

        s.video = true;
        assert!(s.supports_video());
        s.vision = true;
        assert!(s.supports_vision());

        s.reasoning = true;
        assert!(s.supports_reasoning());
        // Sin niveles publicados no se inventan low/medium/high: On/Off.
        assert!(s.reasoning_is_toggle());
        assert_eq!(s.available_reasoning_efforts(), vec!["on", "off"]);
        assert_eq!(s.reasoning_options(), vec!["on", "off"]);
        assert_eq!(s.request_reasoning_effort("on"), None);
        assert_eq!(s.request_reasoning_effort("off"), Some("off".to_string()));

        // Con niveles publicados por el modelo solo se ofrecen esos niveles.
        s.reasoning_efforts = vec![
            " Low ".into(),
            "high".into(),
            "".into(),
            "LOW".into(),
            "medium".into(),
        ];
        assert!(!s.reasoning_is_toggle());
        assert_eq!(
            s.available_reasoning_efforts(),
            vec!["low", "high", "medium"]
        );
        assert_eq!(s.reasoning_options(), vec!["low", "high", "medium"]);
        assert_eq!(s.request_reasoning_effort("high"), Some("high".to_string()));
        // Sin nivel explícito (o `on`/no soportado) se elige un nivel que el
        // modelo sí soporta: medium > high > primero.
        assert_eq!(s.request_reasoning_effort("on"), Some("medium".to_string()));
        assert_eq!(
            s.request_reasoning_effort("auto"),
            Some("medium".to_string())
        );
        assert_eq!(
            s.request_reasoning_effort("minimal"),
            Some("low".to_string())
        );
        assert_eq!(
            s.request_reasoning_effort("xhigh"),
            Some("high".to_string())
        );
        assert_eq!(
            s.request_reasoning_effort("off"),
            Some("medium".to_string())
        );

        // Un modelo sin razonamiento nunca ofrece esfuerzos, aunque tenga lista.
        s.reasoning = false;
        assert!(s.available_reasoning_efforts().is_empty());
    }

    #[test]
    fn catalogo_incluye_kitsune_1_0_0_8b_como_respaldo_gratuito() {
        let models = build_catalog();
        let local = models
            .iter()
            .find(|m| m.id == LOCAL_MODEL_ID)
            .expect("modelo local gratuito en el catálogo");
        assert!(local.is_local());
        assert_eq!(local.display, "Kitsune 0.8B");
        assert_eq!(local.provider_label, "Kitsune Power");
        assert!(!local.has_key());
        // Resuelve sin API key ni endpoint y se enruta al motor nativo.
        let resolved = local
            .resolve_with("", "")
            .expect("el modelo local no exige clave");
        assert!(resolved.is_local());
        assert!(resolved.api_key.is_empty());
        assert!(!resolved.mock);
        // Activo por defecto; solo se desactiva si el usuario lo excluye.
        assert!(provider_is_active_with_disabled(local, &[], "", &[]));
        assert!(!provider_is_active_with_disabled(
            local,
            &[],
            "",
            &[LOCAL_KEY_ENV.to_string()]
        ));
        // Kitsune Power piensa On/Off y piensa por defecto: solo `off`/`none` lo apaga.
        assert_eq!(
            local.available_reasoning_efforts(),
            vec!["on".to_string(), "off".to_string()]
        );
        assert_eq!(local.reasoning_options(), vec!["on", "off"]);
        assert!(local.reasoning_is_toggle());
        assert_eq!(local.request_reasoning_effort("on"), None);
        assert_eq!(local.request_reasoning_effort("auto"), None);
        assert_eq!(
            local.request_reasoning_effort("off"),
            Some("off".to_string())
        );
        assert_eq!(
            local.request_reasoning_effort("none"),
            Some("off".to_string())
        );
        // Con solo el modelo local en el catálogo, es la selección por defecto.
        let solo_local = std::slice::from_ref(local);
        assert_eq!(default_model_index(solo_local, None), 0);
        // Incluso con un proveedor externo con clave, el insignia gana por defecto;
        // una preferencia explícita (CLI) sigue teniendo prioridad.
        let external = spec(
            "externo-x",
            "Externo X",
            "Proveedor X",
            ProviderKind::OpenAiCompatible,
            "PATH",
            "KITSUNE_TEST_URL_X",
            "https://example.invalid/v1",
            128_000,
            4_096,
            1.0,
            2.0,
            0.5,
            1.0,
        );
        assert!(external.has_key());
        let catalogo = vec![external, local.clone()];
        assert_eq!(default_model_index(&catalogo, None), 1);
        assert_eq!(default_model_index(&catalogo, Some("externo-x")), 0);
    }
}
