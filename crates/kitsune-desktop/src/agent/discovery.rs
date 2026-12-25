//! Descubrimiento dinámico de modelos por proveedor: consulta el endpoint de
//! modelos de cada API (OpenAI / NVIDIA NIM / Anthropic / OpenRouter /
//! OpenCode Zen / OpenCode Go / endpoint propio) y devuelve `ModelSpec` listos
//! para el catálogo de la app y el motor.
//!
//! Sobre OpenCode: son dos servicios distintos que comparten la misma API key
//! (`oc_sk_...`):
//! - **OpenCode Zen / Console** (pago por uso con créditos): gateway curado y
//!   benchmarkeado por OpenCode; base OpenAI-compatible
//!   `https://opencode.ai/inference/openai/v1`, catálogo en
//!   `https://opencode.ai/inference/v1/models`.
//! - **OpenCode Go** (suscripción $10/$40): acceso a modelos open coding con
//!   límites mensuales; base `https://opencode.ai/inference/go/openai/v1`,
//!   catálogo en `https://opencode.ai/inference/go/v1/models`.
//!   Requiere `x-opencode-session` estable en cada conversación (lo envía
//!   `agent/client.rs`).
//!
//! Los modelos gratuitos de OpenCode solo funcionan dentro de su cliente
//! (HTTP 403 desde otros harnesses), así que se excluyen del catálogo.

use std::collections::BTreeSet;
use std::sync::OnceLock;
use std::time::Duration;

use serde_json::Value;

use crate::agent::events::ProviderCredential;
use crate::agent::models::{ModelSpec, ProviderKind};
use crate::agent::models_dev_cache::ModelsDevCache;

/// Límite máximo de modelos de chat que se conservan por proveedor tras descubrir.
pub const MAX_DISCOVERED_MODELS: usize = 1000;

/// Metadatos de endpoint de cada proveedor conocido.
#[derive(Clone, Copy, Debug)]
pub struct ProviderEndpoint {
    pub kind: ProviderKind,
    pub default_base_url: &'static str,
    pub base_env: &'static str,
    /// El endpoint de modelos puede listarse sin API key (catálogo público).
    pub public_models: bool,
    /// URL explícita del catálogo de modelos (si difiere de `<base>/models`).
    pub models_url: Option<&'static str>,
    /// Excluir modelos gratuitos que solo funcionan desde el cliente OpenCode.
    pub exclude_free: bool,
}

/// Devuelve el endpoint por defecto según la variable de entorno del proveedor.
pub fn endpoint_for_env(env: &str) -> ProviderEndpoint {
    match env {
        "NVIDIA_API_KEY" => ProviderEndpoint {
            kind: ProviderKind::OpenAiCompatible,
            default_base_url: "https://integrate.api.nvidia.com/v1",
            base_env: "NVIDIA_BASE_URL",
            public_models: false,
            models_url: None,
            exclude_free: false,
        },
        "OPENAI_API_KEY" => ProviderEndpoint {
            kind: ProviderKind::OpenAiCompatible,
            default_base_url: "https://api.openai.com/v1",
            base_env: "OPENAI_BASE_URL",
            public_models: false,
            models_url: None,
            exclude_free: false,
        },
        "ANTHROPIC_API_KEY" => ProviderEndpoint {
            kind: ProviderKind::Anthropic,
            default_base_url: "https://api.anthropic.com",
            base_env: "ANTHROPIC_BASE_URL",
            public_models: false,
            models_url: None,
            exclude_free: false,
        },
        "OPENROUTER_API_KEY" => ProviderEndpoint {
            kind: ProviderKind::OpenAiCompatible,
            default_base_url: "https://openrouter.ai/api/v1",
            base_env: "OPENROUTER_BASE_URL",
            public_models: true,
            models_url: None,
            exclude_free: false,
        },
        "OPENCODE_API_KEY" => ProviderEndpoint {
            kind: ProviderKind::OpenAiCompatible,
            default_base_url: "https://opencode.ai/inference/openai/v1",
            base_env: "OPENCODE_BASE_URL",
            public_models: true,
            models_url: Some("https://opencode.ai/inference/v1/models"),
            exclude_free: true,
        },
        "OPENCODE_GO_API_KEY" => ProviderEndpoint {
            kind: ProviderKind::OpenAiCompatible,
            default_base_url: "https://opencode.ai/inference/go/openai/v1",
            base_env: "OPENCODE_GO_BASE_URL",
            public_models: true,
            models_url: Some("https://opencode.ai/inference/go/v1/models"),
            exclude_free: true,
        },
        "GROQ_API_KEY" => ProviderEndpoint {
            kind: ProviderKind::OpenAiCompatible,
            default_base_url: "https://api.groq.com/openai/v1",
            base_env: "GROQ_BASE_URL",
            public_models: false,
            models_url: None,
            exclude_free: false,
        },
        "DEEPSEEK_API_KEY" => ProviderEndpoint {
            kind: ProviderKind::OpenAiCompatible,
            default_base_url: "https://api.deepseek.com/v1",
            base_env: "DEEPSEEK_BASE_URL",
            public_models: false,
            models_url: None,
            exclude_free: false,
        },
        "MISTRAL_API_KEY" => ProviderEndpoint {
            kind: ProviderKind::OpenAiCompatible,
            default_base_url: "https://api.mistral.ai/v1",
            base_env: "MISTRAL_BASE_URL",
            public_models: false,
            models_url: None,
            exclude_free: false,
        },
        "XAI_API_KEY" => ProviderEndpoint {
            kind: ProviderKind::OpenAiCompatible,
            default_base_url: "https://api.x.ai/v1",
            base_env: "XAI_BASE_URL",
            public_models: false,
            models_url: None,
            exclude_free: false,
        },
        "TOGETHER_API_KEY" => ProviderEndpoint {
            kind: ProviderKind::OpenAiCompatible,
            default_base_url: "https://api.together.xyz/v1",
            base_env: "TOGETHER_BASE_URL",
            public_models: false,
            models_url: None,
            exclude_free: false,
        },
        "FIREWORKS_API_KEY" => ProviderEndpoint {
            kind: ProviderKind::OpenAiCompatible,
            default_base_url: "https://api.fireworks.ai/inference/v1",
            base_env: "FIREWORKS_BASE_URL",
            public_models: false,
            models_url: None,
            exclude_free: false,
        },
        _ => ProviderEndpoint {
            kind: ProviderKind::OpenAiCompatible,
            default_base_url: "https://api.openai.com/v1",
            base_env: "KITSUNE_BASE_URL",
            public_models: false,
            models_url: None,
            exclude_free: false,
        },
    }
}

/// `key_env` estático para `ModelSpec`: variable de entorno que resuelve la key
/// al usar el modelo (OpenCode Go comparte `OPENCODE_API_KEY`).
pub fn static_key_env(cred_env: &str) -> &'static str {
    match cred_env {
        "NVIDIA_API_KEY" => "NVIDIA_API_KEY",
        "OPENAI_API_KEY" => "OPENAI_API_KEY",
        "ANTHROPIC_API_KEY" => "ANTHROPIC_API_KEY",
        "OPENROUTER_API_KEY" => "OPENROUTER_API_KEY",
        "OPENCODE_API_KEY" | "OPENCODE_GO_API_KEY" => "OPENCODE_API_KEY",
        "GROQ_API_KEY" => "GROQ_API_KEY",
        "DEEPSEEK_API_KEY" => "DEEPSEEK_API_KEY",
        "MISTRAL_API_KEY" => "MISTRAL_API_KEY",
        "XAI_API_KEY" => "XAI_API_KEY",
        "TOGETHER_API_KEY" => "TOGETHER_API_KEY",
        "FIREWORKS_API_KEY" => "FIREWORKS_API_KEY",
        _ => "KITSUNE_API_KEY",
    }
}

/// API key efectiva: credencial de sesión → variable de entorno del proveedor
/// → `OPENCODE_API_KEY` (para OpenCode Go). Sin fallback genérico: cada
/// proveedor se activa solo con su propia credencial.
pub fn effective_key(cred: &ProviderCredential) -> Option<String> {
    let inline = cred.key.trim();
    if !inline.is_empty() {
        return Some(inline.to_string());
    }
    let env_key = std::env::var(&cred.env)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    if env_key.is_some() {
        return env_key;
    }
    if cred.env == "OPENCODE_GO_API_KEY" {
        let shared = std::env::var("OPENCODE_API_KEY")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        if shared.is_some() {
            return shared;
        }
    }
    None
}

/// Base URL efectiva: override del usuario → variable de entorno del proveedor
/// → `KITSUNE_BASE_URL` (solo endpoint propio) → default del proveedor.
pub fn effective_base_url(cred: &ProviderCredential) -> String {
    let endpoint = endpoint_for_env(&cred.env);
    let inline = cred.base_url.trim().trim_end_matches('/');
    if !inline.is_empty() {
        return inline.to_string();
    }
    if let Ok(env_url) = std::env::var(endpoint.base_env) {
        let trimmed = env_url.trim().trim_end_matches('/').to_string();
        if !trimmed.is_empty() {
            return trimmed;
        }
    }
    if cred.env == "KITSUNE_API_KEY"
        && let Ok(env_url) = std::env::var("KITSUNE_BASE_URL")
    {
        let trimmed = env_url.trim().trim_end_matches('/').to_string();
        if !trimmed.is_empty() {
            return trimmed;
        }
    }
    endpoint.default_base_url.trim_end_matches('/').to_string()
}

/// Filtra ids que no son modelos de chat (embeddings, rerankers, audio,
/// imagen/vídeo, OCR, moderación, clasificadores, etc.).
///
/// Solo se excluyen familias claramente fuera de chat: nunca se descartan
/// modelos de propósito general ni modelos de chat con visión (`*-vl-*`).
pub fn is_chat_model(id: &str) -> bool {
    let lower = id.to_ascii_lowercase();
    if lower.trim().is_empty() {
        return false;
    }
    const NON_CHAT: &[&str] = &[
        // Embeddings, reranking y recuperación.
        "embed",
        "rerank",
        "retriev",
        "bge-",
        "bge_",
        "nv-embed",
        "voyage",
        "text-similarity",
        // Audio y voz (TTS/ASR).
        "whisper",
        "tts",
        "speech",
        "audio",
        // Generación de imagen y vídeo / difusión.
        "dall-e",
        "gpt-image",
        "imagen",
        "flux",
        "sdxl",
        "stable-diffusion",
        "diffusion",
        "video",
        "cosmos",
        // Visión pura y OCR (sin tocar modelos de chat con visión).
        "clip",
        "siglip",
        "ocr",
        "detect",
        // Moderación, seguridad, recompensa y clasificadores.
        "moderation",
        "guard",
        "guider",
        "reward",
        "calibration",
        "ising",
        "pplx-decider",
        "gliner",
        // Traducción dedicada y familias Riva.
        "translat",
        "riva-",
    ];
    !NON_CHAT.iter().any(|n| lower.contains(n))
}

fn parse_price_per_million(value: Option<&Value>) -> f64 {
    let Some(v) = value else { return 0.0 };
    let parsed = match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    };
    parsed
        .map(|p| p * 1_000_000.0)
        .filter(|p| p.is_finite() && *p >= 0.0)
        .unwrap_or(0.0)
}

fn parse_direct_price(value: Option<&Value>) -> Option<f64> {
    let v = value?;
    let parsed = match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    };
    parsed.filter(|p| p.is_finite() && *p >= 0.0)
}

/// Devuelve `(ventana, explícita)`. Solo hay ventana conocida si el proveedor
/// publica un límite explícito (`/limit/context` o campos de contexto);
/// en caso contrario devuelve `(0, false)` (desconocida). Nunca se estima a
/// partir del id: la caché de models.dev puede completarla después.
fn pick_context_window(item: &Value, _id: &str) -> (u64, bool) {
    if let Some(n) = item
        .pointer("/limit/context")
        .and_then(|v| v.as_u64())
        .filter(|n| *n >= 8_000)
    {
        return (n.min(2_000_000), true);
    }
    for key in [
        "context_length",
        "context_window",
        "max_context_length",
        "max_model_len",
        "max_input_tokens",
    ] {
        if let Some(n) = item.get(key).and_then(|v| v.as_u64())
            && n >= 8_000
        {
            return (n.min(2_000_000), true);
        }
    }
    (0, false)
}

fn pick_max_output(item: &Value) -> u32 {
    item.pointer("/limit/output")
        .and_then(|v| v.as_u64())
        .map(|n| n.clamp(512, 16_384) as u32)
        .unwrap_or(8_192)
}

#[derive(Debug, Clone)]
struct ParsedModel {
    id: String,
    display: Option<String>,
    context: u64,
    /// `true` si el proveedor publicó una ventana explícita; `false` si es
    /// desconocida (0) y puede completarse desde la caché de models.dev.
    context_explicit: bool,
    max_output: u32,
    input_per_m: f64,
    output_per_m: f64,
    cache_read_mult: Option<f64>,
    cache_write_mult: Option<f64>,
}

fn parse_model_entries(value: &Value) -> Vec<ParsedModel> {
    let array = value
        .get("data")
        .and_then(|v| v.as_array())
        .or_else(|| value.get("models").and_then(|v| v.as_array()))
        .or_else(|| value.as_array());
    let Some(items) = array else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        let (id, display) = match item {
            Value::String(s) => (s.trim().to_string(), None),
            Value::Object(obj) => {
                // Los catálogos con `type` (models.dev / OpenCode) solo ofrecen
                // `chat` para sesiones; descartamos decision/image/video/etc.
                if let Some(kind) = obj.get("type").and_then(|v| v.as_str())
                    && !kind.eq_ignore_ascii_case("chat")
                {
                    continue;
                }
                let id = obj
                    .get("id")
                    .or_else(|| obj.get("name"))
                    .or_else(|| obj.get("model"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let display = obj
                    .get("display_name")
                    .or_else(|| obj.get("name"))
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty() && s != &id);
                (id, display)
            }
            _ => continue,
        };
        if id.is_empty() {
            continue;
        }
        let (context, context_explicit) = pick_context_window(item, &id);
        let max_output = pick_max_output(item);
        // Precio estilo models.dev (por 1M): `cost.text.input.price`.
        let direct_input = parse_direct_price(item.pointer("/cost/text/input/price"));
        let direct_output = parse_direct_price(item.pointer("/cost/text/output/price"));
        // Precio estilo OpenRouter (por token): `pricing.prompt` * 1e6.
        let pricing = item.get("pricing");
        let input_per_m = direct_input.unwrap_or_else(|| {
            parse_price_per_million(
                pricing
                    .and_then(|p| p.get("prompt"))
                    .or_else(|| item.get("input_price")),
            )
        });
        let output_per_m = direct_output.unwrap_or_else(|| {
            parse_price_per_million(
                pricing
                    .and_then(|p| p.get("completion"))
                    .or_else(|| item.get("output_price")),
            )
        });
        let (cache_read_mult, cache_write_mult) = if input_per_m > 0.0 {
            (
                parse_direct_price(item.pointer("/cost/text/input/cache/read"))
                    .map(|p| p / input_per_m),
                parse_direct_price(item.pointer("/cost/text/input/cache/write"))
                    .map(|p| p / input_per_m),
            )
        } else {
            (None, None)
        };
        out.push(ParsedModel {
            id,
            display,
            context,
            context_explicit,
            max_output,
            input_per_m,
            output_per_m,
            cache_read_mult,
            cache_write_mult,
        });
    }
    out
}

fn build_spec(cred: &ProviderCredential, parsed: &ParsedModel) -> ModelSpec {
    let endpoint = endpoint_for_env(&cred.env);
    let (default_read, default_write) = match endpoint.kind {
        ProviderKind::Anthropic => (0.1, 1.25),
        _ => (0.5, 1.0),
    };
    ModelSpec {
        id: parsed.id.clone(),
        display: parsed.display.clone().unwrap_or_else(|| parsed.id.clone()),
        provider_label: cred.label.clone(),
        kind: endpoint.kind,
        key_env: static_key_env(&cred.env),
        base_url_env: endpoint.base_env,
        default_base_url: effective_base_url(cred),
        context_window: parsed.context,
        max_output: parsed.max_output,
        input_per_m: parsed.input_per_m,
        output_per_m: parsed.output_per_m,
        cache_read_mult: parsed.cache_read_mult.unwrap_or(default_read),
        cache_write_mult: parsed.cache_write_mult.unwrap_or(default_write),
        reasoning: false,
        vision: false,
        video: false,
        tool_call: true,
        reasoning_efforts: Vec::new(),
    }
}

/// Construye el `ModelSpec` a partir de un modelo parseado, completando con la
/// caché de models.dev solo los datos que el proveedor no publicó: ventana de
/// contexto (si no hay límite explícito), salida máxima cuando sigue en el
/// valor por defecto (8192) y precios cuando son 0. Si tampoco están en la
/// caché, la ventana queda en 0 (desconocida).
fn build_spec_with_cache(
    cred: &ProviderCredential,
    mut parsed: ParsedModel,
    cache: &ModelsDevCache,
) -> ModelSpec {
    let mut capabilities: Option<(bool, bool, bool, bool, Vec<String>)> = None;
    if let Some(info) = cache.lookup(&cred.env, &parsed.id) {
        if !parsed.context_explicit
            && parsed.context == 0
            && let Some(win) = info.context_window
            && win >= 8_000
        {
            parsed.context = win.clamp(8_000, 2_000_000);
        }
        // `8_192` es el valor de `pick_max_output` cuando el proveedor no
        // publicó `limit.output`; un valor distinto es explícito y prevalece.
        if parsed.max_output == 8_192
            && let Some(max_out) = info.max_output
        {
            parsed.max_output = max_out.clamp(512, 16_384);
        }
        if parsed.input_per_m == 0.0
            && let Some(input) = info.input_per_m.filter(|p| p.is_finite() && *p > 0.0)
        {
            parsed.input_per_m = input;
        }
        if parsed.output_per_m == 0.0
            && let Some(output) = info.output_per_m.filter(|p| p.is_finite() && *p > 0.0)
        {
            parsed.output_per_m = output;
        }
        capabilities = Some((
            info.reasoning.unwrap_or(false),
            info.vision.unwrap_or(false),
            info.video.unwrap_or(false),
            info.tool_call.unwrap_or(true),
            info.reasoning_efforts.clone(),
        ));
    }
    let mut spec = build_spec(cred, &parsed);
    if let Some((reasoning, vision, video, tool_call, reasoning_efforts)) = capabilities {
        spec.reasoning = reasoning;
        spec.vision = vision;
        spec.video = video;
        spec.tool_call = tool_call;
        spec.reasoning_efforts = reasoning_efforts;
    }
    spec
}

/// Construye el `ModelSpec` apropiado para una credencial configurada.
/// La ventana de contexto queda en 0 (desconocida) porque aquí no hay caché
/// ni respuesta del proveedor de la que leerla.
#[cfg(test)]
pub fn spec_for_provider(cred: &ProviderCredential, id: &str) -> ModelSpec {
    let parsed = ParsedModel {
        id: id.to_string(),
        display: None,
        context: 0,
        context_explicit: false,
        max_output: 8_192,
        input_per_m: 0.0,
        output_per_m: 0.0,
        cache_read_mult: None,
        cache_write_mult: None,
    };
    build_spec(cred, &parsed)
}

/// ¿Se puede consultar el catálogo de este proveedor (tiene key o su endpoint
/// de modelos es público)?
pub fn can_discover(cred: &ProviderCredential) -> bool {
    effective_key(cred).is_some() || endpoint_for_env(&cred.env).public_models
}

/// URL del catálogo de modelos según el proveedor y si hay base personalizada.
fn models_url_for(cred: &ProviderCredential, endpoint: &ProviderEndpoint, base: &str) -> String {
    let custom_base = !cred.base_url.trim().is_empty();
    if endpoint.kind == ProviderKind::Anthropic {
        let root = if base.ends_with("/v1") {
            base.to_string()
        } else {
            format!("{base}/v1")
        };
        return format!("{root}/models?limit=1000");
    }
    if !custom_base && let Some(url) = endpoint.models_url {
        return url.to_string();
    }
    format!("{base}/models")
}

/// Cliente HTTP compartido por todo el proceso para el descubrimiento de
/// modelos: reutiliza el pool de conexiones y la sesión TLS entre proveedores
/// y llamadas en lugar de crear un cliente nuevo en cada consulta.
/// Sin timeout global: cada petición aplica su propio límite de 15 s.
fn discovery_http_client() -> &'static reqwest::Client {
    static DISCOVERY_HTTP: OnceLock<reqwest::Client> = OnceLock::new();
    DISCOVERY_HTTP.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .user_agent("Kitsune/0.1 (GPUI; Blood harness)")
            .tcp_nodelay(true)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    })
}

/// Sanea un fragmento de respuesta de error de un proveedor para mostrarlo en
/// la UI: elimina saltos de línea, redacta tokens que parezcan secretos
/// (`sk-…`, `Bearer …`, `api_key…`, `authorization…`, etc.) y trunca a 120
/// caracteres. Nunca se devuelve el cuerpo crudo sin pasar por aquí.
fn sanitized_error_snippet(body: &str) -> String {
    let mut out = String::new();
    let mut redact_next = false;
    for raw in body.split_whitespace() {
        let lower = raw.to_ascii_lowercase();
        let marker = lower.contains("sk-")
            || lower.contains("bearer")
            || lower.contains("api_key")
            || lower.contains("apikey")
            || lower.contains("api-key")
            || lower.contains("authorization")
            || lower.contains("secret");
        // Cabeceras/campos cuyo valor viene en el token siguiente (`Bearer X`,
        // `Authorization: X`, `"api_key": "X"`).
        let introduces_value = lower.contains("bearer")
            || lower.contains("authorization")
            || ((lower.contains("api_key")
                || lower.contains("apikey")
                || lower.contains("api-key"))
                && (lower.ends_with(':') || (!lower.contains('=') && !lower.contains(':'))));
        let piece = if marker || redact_next {
            "[redactado]"
        } else {
            raw
        };
        redact_next = introduces_value;
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(piece);
        if out.chars().count() >= 120 {
            break;
        }
    }
    out.chars().take(120).collect()
}

/// Consulta el endpoint de modelos del proveedor y devuelve el catálogo
/// descubierto (ordenado, deduplicado y filtrado a modelos de chat).
#[cfg(test)]
pub async fn fetch_provider_models(cred: &ProviderCredential) -> Result<Vec<ModelSpec>, String> {
    let cache = ModelsDevCache::default();
    fetch_provider_models_with_cache(cred, &cache).await
}

/// Como [`fetch_provider_models`], pero completando las ventanas de contexto
/// que el proveedor no publica con la caché local de models.dev.
/// Si ninguna de las dos fuentes conoce la ventana, queda en 0 (desconocida).
pub async fn fetch_provider_models_with_cache(
    cred: &ProviderCredential,
    cache: &ModelsDevCache,
) -> Result<Vec<ModelSpec>, String> {
    let endpoint = endpoint_for_env(&cred.env);
    let key = effective_key(cred);
    if key.is_none() && !endpoint.public_models {
        return Err(format!(
            "Sin API key para {}: guarda una key en Ajustes → Proveedores o exporta {}.",
            cred.label, cred.env
        ));
    }
    let base = effective_base_url(cred);
    let url = models_url_for(cred, &endpoint, &base);
    let client = discovery_http_client();
    let request = if endpoint.kind == ProviderKind::Anthropic {
        let mut req = client.get(&url).header("anthropic-version", "2023-06-01");
        if let Some(key) = key.as_deref() {
            req = req.header("x-api-key", key);
        }
        req
    } else {
        let req = client.get(&url);
        match key.as_deref() {
            Some(key) => req.bearer_auth(key),
            None => req,
        }
    };
    let response = request
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| format!("No se pudo consultar {}: {e}", cred.label))?;
    let status = response.status();
    let body = response
        .text()
        .await
        .map_err(|e| format!("Respuesta inválida de {}: {e}", cred.label))?;
    if !status.is_success() {
        let snippet = sanitized_error_snippet(&body);
        return Err(format!(
            "{} respondió HTTP {} al listar modelos{}",
            cred.label,
            status.as_u16(),
            if snippet.is_empty() {
                String::new()
            } else {
                format!(": {snippet}")
            }
        ));
    }
    let value: Value = serde_json::from_str(&body)
        .map_err(|e| format!("JSON inválido al listar modelos de {}: {e}", cred.label))?;
    let entries = parse_model_entries(&value);
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut specs: Vec<ModelSpec> = Vec::new();
    for parsed in entries {
        if !is_chat_model(&parsed.id) || !seen.insert(parsed.id.clone()) {
            continue;
        }
        // En OpenCode los modelos gratuitos solo funcionan dentro de su cliente.
        if endpoint.exclude_free && parsed.input_per_m <= 0.0 && parsed.output_per_m <= 0.0 {
            continue;
        }
        specs.push(build_spec_with_cache(cred, parsed, cache));
    }
    specs.sort_by_key(|m| m.id.to_ascii_lowercase());
    specs.truncate(MAX_DISCOVERED_MODELS);
    if specs.is_empty() {
        return Err(format!(
            "{} no devolvió modelos de chat utilizables.",
            cred.label
        ));
    }
    Ok(specs)
}

/// Sustituye los modelos de un proveedor en el catálogo (conservando el resto:
/// otros proveedores y el orden).
pub fn merge_provider_models(
    models: &mut Vec<ModelSpec>,
    provider_label: &str,
    fresh: Vec<ModelSpec>,
) {
    let insert_at = models
        .iter()
        .position(|m| m.provider_label == provider_label)
        .unwrap_or(models.len());
    models.retain(|m| m.provider_label != provider_label);
    let insert_at = insert_at.min(models.len());
    for (offset, spec) in fresh.into_iter().enumerate() {
        models.insert(insert_at + offset, spec);
    }
}

/// Elimina los modelos descubiertos de un proveedor (al desconectar su key) y
/// restaura los modelos integrados de reserva para ese proveedor.
#[allow(dead_code)]
pub fn clear_provider_models(
    models: &mut Vec<ModelSpec>,
    provider_label: &str,
    fallback: Vec<ModelSpec>,
) {
    let insert_at = models
        .iter()
        .position(|m| m.provider_label == provider_label)
        .unwrap_or(models.len());
    models.retain(|m| m.provider_label != provider_label);
    let restored: Vec<ModelSpec> = fallback
        .into_iter()
        .filter(|m| m.provider_label == provider_label)
        .collect();
    let insert_at = insert_at.min(models.len());
    for (offset, spec) in restored.into_iter().enumerate() {
        models.insert(insert_at + offset, spec);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::models::build_catalog;

    #[test]
    fn parsea_openai_y_filtra_embeddings_y_deduplica() {
        let body = serde_json::json!({
            "object": "list",
            "data": [
                {"id": "gpt-4o-mini", "owned_by": "openai"},
                {"id": "text-embedding-3-large"},
                {"id": "gpt-4o-mini"},
                {"id": "nvidia/nemotron-3.5-lightning-30b-a3b"}
            ]
        });
        let entries = parse_model_entries(&body);
        let ids: Vec<String> = entries
            .iter()
            .map(|m| m.id.clone())
            .filter(|id| is_chat_model(id))
            .collect();
        assert!(ids.contains(&"gpt-4o-mini".to_string()));
        assert!(ids.contains(&"nvidia/nemotron-3.5-lightning-30b-a3b".to_string()));
        assert!(!ids.iter().any(|id| id.contains("embed")));
    }

    #[test]
    fn excluye_familias_no_chat_y_conserva_chat_y_vision() {
        for id in [
            "nvidia/nvclip",
            "nvidia/cosmos-reason2-8b",
            "nvidia/ai-synthetic-video-detector",
            "nvidia/riva-translate-4b-instruct-v2",
            "nvidia/ising-calibration-1.5-31b",
            "fastino/gliner2-pii",
            "perplexity-ai/pplx-decider-v1.3",
            "text-embedding-3-large",
            "BAAI/bge-reranker-v2-m3",
            "nvidia/nv-embed-v1",
            "openai/whisper-large-v3",
            "openai/tts-1",
            "openai/gpt-4o-audio-preview",
            "openai/dall-e-3",
            "openai/gpt-image-1",
            "black-forest-labs/flux-schnell",
            "stabilityai/stable-diffusion-xl-base-1.0",
            "deepseek-ai/deepseek-ocr",
            "omni-moderation-latest",
            "nvidia/llama-3.1-nemoguard-8b-content-safety",
            "nvidia/llama-3.1-8b-guider",
            "Skywork/Skywork-Reward-Llama-3.1-8B",
            "google/siglip-so400m-patch14-384",
            "",
            "   ",
        ] {
            assert!(!is_chat_model(id), "{id:?} no debería listarse como chat");
        }
        for id in [
            "gpt-4o-mini",
            "gpt-5.4-nano",
            "claude-sonnet-4-5",
            "claude-opus-4-1",
            "gemini-2.5-pro",
            "google/gemma-3-12b-it",
            "nvidia/nemotron-3.5-lightning-30b-a3b",
            "nvidia/nemotron-3.5-super-vl-120b-a12b",
            "qwen/qwen2.5-vl-72b-instruct",
            "mistralai/mistral-large-2411",
            "meta-llama/llama-3.1-70b-instruct",
            "stepfun-ai/step-5-preview",
            "minimaxai/minimax-m3.1-flash",
            "moonshotai/kimi-k3.1-pro",
            "z-ai/glm-5.3-flash",
            "thinkingmachines/inkling-2-small",
            "poolside/laguna-xs-2.1",
        ] {
            assert!(is_chat_model(id), "{id:?} debería conservarse como chat");
        }
    }

    #[test]
    fn parsea_openrouter_con_contexto_y_precio() {
        let body = serde_json::json!({
            "data": [{
                "id": "anthropic/claude-sonnet-4.5",
                "name": "Claude Sonnet 4.5",
                "context_length": 1000000,
                "pricing": {"prompt": "0.000003", "completion": "0.000015"}
            }]
        });
        let entries = parse_model_entries(&body);
        assert_eq!(entries.len(), 1);
        let m = &entries[0];
        assert_eq!(m.id, "anthropic/claude-sonnet-4.5");
        assert_eq!(m.display.as_deref(), Some("Claude Sonnet 4.5"));
        assert_eq!(m.context, 1_000_000);
        assert!(m.context_explicit);
        assert!((m.input_per_m - 3.0).abs() < 1e-9);
        assert!((m.output_per_m - 15.0).abs() < 1e-9);
    }

    #[test]
    fn parsea_opencode_models_dev_con_limites_costes_y_tipos() {
        let body = serde_json::json!({
            "object": "list",
            "data": [
                {
                    "id": "claude-sonnet-5",
                    "name": "Claude Sonnet 5",
                    "type": "chat",
                    "limit": {"context": 1000000, "output": 128000},
                    "cost": {"text": {
                        "input": {"price": 2, "cache": {"read": 0.1, "write": 2.5}},
                        "output": {"price": 10}
                    }}
                },
                {"id": "jev-1.13", "name": "Jev", "type": "decision"},
                {"id": "gpt-image-2", "name": "Image", "type": "image"},
                {"id": "mimo-v2.6-flash-free", "name": "MiMo Free", "type": "chat",
                 "limit": {"context": 200000}, "cost": {"text": {
                    "input": {"price": 0}, "output": {"price": 0}}}},
                {"id": "gpt-5.4-nano", "name": "GPT 5.4 Nano", "type": "chat",
                 "cost": {"text": {"input": {"price": 0.2}, "output": {"price": 1.25}}}}
            ]
        });
        let entries = parse_model_entries(&body);
        // Solo type == "chat"
        assert!(
            entries
                .iter()
                .all(|m| m.id != "jev-1.13" && m.id != "gpt-image-2")
        );
        assert_eq!(entries.len(), 3);
        let claude = entries.iter().find(|m| m.id == "claude-sonnet-5").unwrap();
        assert_eq!(claude.context, 1_000_000);
        assert!(claude.context_explicit);
        assert_eq!(claude.max_output, 16_384); // clamp de limit.output=128000
        assert!((claude.input_per_m - 2.0).abs() < 1e-9);
        assert!((claude.output_per_m - 10.0).abs() < 1e-9);
        assert!((claude.cache_read_mult.unwrap() - 0.05).abs() < 1e-9);
        assert!((claude.cache_write_mult.unwrap() - 1.25).abs() < 1e-9);
        // El filtro de gratis ocurre en fetch_provider_models según endpoint.
        let free = entries
            .iter()
            .find(|m| m.id == "mimo-v2.6-flash-free")
            .unwrap();
        assert_eq!(free.input_per_m, 0.0);
        assert_eq!(free.output_per_m, 0.0);
        assert_eq!(free.context, 200_000);
        assert!(free.context_explicit);
        // Sin límite publicado, la ventana queda desconocida (0), no estimada.
        let nano = entries.iter().find(|m| m.id == "gpt-5.4-nano").unwrap();
        assert_eq!(nano.context, 0);
        assert!(!nano.context_explicit);
    }

    #[test]
    fn cache_models_dev_aporta_capacidades_y_esfuerzos() {
        let cred = ProviderCredential::new("OPENAI_API_KEY", "OpenAI");
        let cache = ModelsDevCache::from_models_dev_api(
            r#"{
                "openai": {
                    "models": {
                        "gpt-reasoner": {
                            "reasoning": true,
                            "tool_call": true,
                            "reasoning_options": [
                                {"type": "effort", "values": ["Low", "medium", "high", "low"]},
                                {"type": "budget_tokens"}
                            ],
                            "modalities": {"input": ["text", "image", "video"]},
                            "limit": {"context": 200000}
                        },
                        "gpt-sin-tools": {
                            "reasoning": false,
                            "tool_call": false,
                            "limit": {"context": 128000}
                        }
                    }
                }
            }"#,
        );
        let body = serde_json::json!({
            "data": [
                {"id": "gpt-reasoner"},
                {"id": "gpt-sin-tools"},
                {"id": "gpt-desconocido"}
            ]
        });
        let specs: Vec<ModelSpec> = parse_model_entries(&body)
            .into_iter()
            .map(|parsed| build_spec_with_cache(&cred, parsed, &cache))
            .collect();
        assert_eq!(specs.len(), 3);

        let reasoner = specs
            .iter()
            .find(|m| m.id == "gpt-reasoner")
            .expect("reasoner");
        assert!(reasoner.reasoning);
        assert!(reasoner.supports_reasoning());
        assert!(reasoner.vision);
        assert!(reasoner.supports_vision());
        assert!(reasoner.video);
        assert!(reasoner.supports_video());
        assert!(reasoner.tool_call);
        assert!(reasoner.supports_tools());
        assert_eq!(reasoner.reasoning_efforts, vec!["low", "medium", "high"]);
        assert_eq!(
            reasoner.available_reasoning_efforts(),
            vec!["low", "medium", "high"]
        );

        let no_tools = specs
            .iter()
            .find(|m| m.id == "gpt-sin-tools")
            .expect("sin tools");
        assert!(!no_tools.reasoning);
        assert!(!no_tools.vision);
        assert!(!no_tools.video);
        assert!(!no_tools.supports_video());
        assert!(!no_tools.tool_call);
        assert!(no_tools.reasoning_efforts.is_empty());
        assert!(no_tools.available_reasoning_efforts().is_empty());

        // Sin entrada en la caché se mantienen los valores por defecto seguros.
        let unknown = specs
            .iter()
            .find(|m| m.id == "gpt-desconocido")
            .expect("desconocido");
        assert!(!unknown.reasoning);
        assert!(!unknown.vision);
        assert!(!unknown.video);
        assert!(unknown.tool_call);
        assert!(unknown.reasoning_efforts.is_empty());

        // El formato de caché local (`reasoning_efforts` + `tool_call`) también
        // completa las capacidades.
        let wrapped = ModelsDevCache::from_json_str(
            r#"{"models_dev": {
                "openai/gpt-reasoner": {
                    "context_window": 200000,
                    "reasoning": true,
                    "vision": true,
                    "video": true,
                    "tool_call": true,
                    "reasoning_efforts": ["low", "medium", "high"]
                }
            }}"#,
        );
        let parsed = parse_model_entries(&serde_json::json!({"data": [{"id": "gpt-reasoner"}]}))
            .into_iter()
            .next()
            .expect("modelo parseado");
        let spec = build_spec_with_cache(&cred, parsed, &wrapped);
        assert!(spec.reasoning);
        assert!(spec.vision);
        assert!(spec.video);
        assert!(spec.supports_video());
        assert!(spec.tool_call);
        assert_eq!(spec.reasoning_efforts, vec!["low", "medium", "high"]);
    }

    #[test]
    fn parsea_anthropic_y_lista_simple() {
        let body = serde_json::json!({
            "data": [
                {"id": "claude-opus-4-1", "display_name": "Claude Opus 4.1"},
                {"id": "claude-haiku-4-5", "display_name": "Claude Haiku 4.5"}
            ]
        });
        let entries = parse_model_entries(&body);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].display.as_deref(), Some("Claude Opus 4.1"));
        let body = serde_json::json!({"models": ["llama3.2:latest", "qwen3:8b"]});
        let entries = parse_model_entries(&body);
        assert_eq!(entries.len(), 2);
    }

    #[test]
    fn sin_limite_ni_cache_la_ventana_queda_desconocida() {
        let body = serde_json::json!({
            "data": [
                {"id": "claude-sonnet-4-5"},
                {"id": "gpt-4o-mini"},
                {"id": "mi-modelo-local"}
            ]
        });
        let entries = parse_model_entries(&body);
        assert_eq!(entries.len(), 3);
        for m in &entries {
            assert_eq!(m.context, 0, "no se inventa ventana para {}", m.id);
            assert!(!m.context_explicit);
        }
        let cred = ProviderCredential::new("OPENAI_API_KEY", "OpenAI");
        let cache = ModelsDevCache::default();
        for parsed in entries {
            let spec = build_spec_with_cache(&cred, parsed, &cache);
            assert_eq!(
                spec.context_window, 0,
                "sin proveedor ni caché la ventana es desconocida"
            );
        }
    }

    #[test]
    fn cache_models_dev_aporta_ventana_si_falta_limite_explicito() {
        let body = serde_json::json!({
            "data": [
                {"id": "gpt-4o-mini"},
                {"id": "modelo-fuera-de-cache"}
            ]
        });
        let entries = parse_model_entries(&body);
        assert_eq!(entries.len(), 2);
        assert!(
            entries
                .iter()
                .all(|m| !m.context_explicit && m.context == 0)
        );

        let cred = ProviderCredential::new("OPENAI_API_KEY", "OpenAI");
        let cache = ModelsDevCache::from_json_str(
            r#"{"models_dev": {
                "openai/gpt-4o-mini": {"context_window": 128000},
                "openai/modelo-fuera-de-cache": {"context_window": 4000}
            }}"#,
        );
        let mut iter = entries.into_iter();
        let Some(known) = iter.next() else {
            panic!("debe haber un primer modelo parseado");
        };
        let spec = build_spec_with_cache(&cred, known, &cache);
        assert_eq!(spec.id, "gpt-4o-mini");
        assert_eq!(spec.context_window, 128_000);

        // Ventanas menores al mínimo razonable se ignoran (queda desconocida).
        let Some(tiny) = iter.next() else {
            panic!("debe haber un segundo modelo parseado");
        };
        let spec = build_spec_with_cache(&cred, tiny, &cache);
        assert_eq!(spec.id, "modelo-fuera-de-cache");
        assert_eq!(spec.context_window, 0);

        // Ventanas enormes se limitan a 2M.
        let huge = ModelsDevCache::from_json_str(
            r#"{"models_dev": {"openai/gpt-4o-mini": {"context_window": 9000000}}}"#,
        );
        let parsed = parse_model_entries(&serde_json::json!({"data": [{"id": "gpt-4o-mini"}]}))
            .into_iter()
            .next();
        let Some(parsed) = parsed else {
            panic!("modelo parseado");
        };
        let spec = build_spec_with_cache(&cred, parsed, &huge);
        assert_eq!(spec.context_window, 2_000_000);
    }

    #[test]
    fn limite_explicito_del_proveedor_prevalece_sobre_la_cache() {
        let body = serde_json::json!({
            "data": [{
                "id": "gpt-4o-mini",
                "name": "GPT-4o mini",
                "context_length": 32000
            }]
        });
        let entries = parse_model_entries(&body);
        assert_eq!(entries.len(), 1);
        assert!(entries[0].context_explicit);
        assert_eq!(entries[0].context, 32_000);

        let cred = ProviderCredential::new("OPENAI_API_KEY", "OpenAI");
        let cache = ModelsDevCache::from_json_str(
            r#"{"models_dev": {"openai/gpt-4o-mini": {"context_window": 1000000}}}"#,
        );
        let Some(parsed) = entries.into_iter().next() else {
            panic!("modelo parseado");
        };
        let spec = build_spec_with_cache(&cred, parsed, &cache);
        assert_eq!(
            spec.context_window, 32_000,
            "el límite explícito del proveedor no se sustituye por la caché"
        );
    }

    #[test]
    fn cache_models_dev_completa_salida_y_precios_si_faltan() {
        // Caché con el formato crudo de models.dev (también aceptado por from_json_str).
        let cache = ModelsDevCache::from_json_str(
            r#"{
                "openai": {
                    "models": {
                        "gpt-4o-mini": {
                            "limit": {"context": 128000, "output": 32768},
                            "cost": {"input": 0.15, "output": 0.6},
                            "reasoning": false,
                            "modalities": {"input": ["text", "image"]}
                        },
                        "gpt-salida-explicita": {
                            "limit": {"context": 200000, "output": 32768},
                            "cost": {"input": 5.0, "output": 10.0}
                        }
                    }
                }
            }"#,
        );
        let body = serde_json::json!({
            "data": [
                {"id": "gpt-4o-mini"},
                {
                    "id": "gpt-salida-explicita",
                    "limit": {"context": 32000, "output": 4096},
                    "cost": {"text": {
                        "input": {"price": 1.0},
                        "output": {"price": 2.0}
                    }}
                },
                {"id": "gpt-sin-cache"}
            ]
        });
        let cred = ProviderCredential::new("OPENAI_API_KEY", "OpenAI");
        let specs: Vec<ModelSpec> = parse_model_entries(&body)
            .into_iter()
            .map(|parsed| build_spec_with_cache(&cred, parsed, &cache))
            .collect();
        assert_eq!(specs.len(), 3);

        let mini = specs
            .iter()
            .find(|m| m.id == "gpt-4o-mini")
            .expect("gpt-4o-mini");
        assert_eq!(mini.context_window, 128_000);
        assert_eq!(mini.max_output, 16_384, "salida de caché limitada a 16384");
        assert!((mini.input_per_m - 0.15).abs() < 1e-9);
        assert!((mini.output_per_m - 0.6).abs() < 1e-9);

        // Lo publicado explícitamente por el proveedor prevalece sobre la caché.
        let explicit = specs
            .iter()
            .find(|m| m.id == "gpt-salida-explicita")
            .expect("gpt-salida-explicita");
        assert_eq!(explicit.context_window, 32_000);
        assert_eq!(explicit.max_output, 4096);
        assert!((explicit.input_per_m - 1.0).abs() < 1e-9);
        assert!((explicit.output_per_m - 2.0).abs() < 1e-9);

        // Sin datos en ninguna de las dos fuentes no se inventa nada.
        let unknown = specs
            .iter()
            .find(|m| m.id == "gpt-sin-cache")
            .expect("sin-cache");
        assert_eq!(unknown.context_window, 0);
        assert_eq!(unknown.max_output, 8_192);
        assert_eq!(unknown.input_per_m, 0.0);
        assert_eq!(unknown.output_per_m, 0.0);
    }

    #[test]
    fn limite_de_catalogo_es_mil() {
        assert_eq!(MAX_DISCOVERED_MODELS, 1000);
    }

    #[test]
    fn snippet_de_error_redacta_secretos_y_compacta() {
        let raw = "{\n  \"error\": \"Invalid key sk-proj-abcdef123456\"\n}\nAuthorization: Bearer abc.def.ghi\napi_key=super-secreta";
        let clean = sanitized_error_snippet(raw);
        assert!(!clean.contains("sk-proj"));
        assert!(!clean.contains("abc.def.ghi"));
        assert!(!clean.contains("super-secreta"));
        assert!(!clean.contains('\n'));
        assert!(clean.contains("[redactado]"));
        assert!(clean.chars().count() <= 120);
        // Un mensaje normal sin secretos se conserva en una sola línea.
        let normal = "{\"error\":{\"message\":\"model not found\"}}";
        let clean_normal = sanitized_error_snippet(normal);
        assert_eq!(clean_normal, normal);
        // Truncado a 120 caracteres.
        let long = "x".repeat(300);
        assert_eq!(sanitized_error_snippet(&long).chars().count(), 120);
        // Cuerpo vacío o solo espacios.
        assert!(sanitized_error_snippet("  \n\t ").is_empty());
    }

    #[test]
    fn merge_reemplaza_solo_el_proveedor_y_conserva_el_resto() {
        let mut models = build_catalog();
        let before_len = models.len();
        let cred = ProviderCredential::new("OPENCODE_API_KEY", "OpenCode Zen");
        let fresh = vec![
            spec_for_provider(&cred, "grok-code"),
            spec_for_provider(&cred, "qwen3-coder"),
        ];
        merge_provider_models(&mut models, "OpenCode Zen", fresh);
        assert_eq!(models.len(), before_len + 2);
        assert!(models.iter().all(|m| !m.is_mock()));
        assert!(models.iter().any(|m| m.id == "claude-sonnet-4-5"));
        assert_eq!(
            models
                .iter()
                .filter(|m| m.provider_label == "OpenCode Zen")
                .count(),
            2
        );
        let fresh = vec![spec_for_provider(&cred, "grok-code")];
        merge_provider_models(&mut models, "OpenCode Zen", fresh);
        assert_eq!(
            models
                .iter()
                .filter(|m| m.provider_label == "OpenCode Zen")
                .count(),
            1
        );
        let nv = ProviderCredential::new("NVIDIA_API_KEY", "NVIDIA NIM");
        let fresh = vec![spec_for_provider(
            &nv,
            "nvidia/llama-3.1-nemotron-70b-instruct",
        )];
        merge_provider_models(&mut models, "NVIDIA NIM", fresh);
        assert_eq!(
            models
                .iter()
                .filter(|m| m.provider_label == "NVIDIA NIM")
                .count(),
            1
        );
        // Al limpiar un proveedor se restauran sus built-ins de reserva.
        clear_provider_models(&mut models, "OpenCode Zen", build_catalog());
        assert_eq!(
            models
                .iter()
                .filter(|m| m.provider_label == "OpenCode Zen")
                .count(),
            0
        );
    }

    #[test]
    fn endpoints_de_opencode_zen_y_go() {
        let zen = endpoint_for_env("OPENCODE_API_KEY");
        assert_eq!(
            zen.default_base_url,
            "https://opencode.ai/inference/openai/v1"
        );
        assert_eq!(
            zen.models_url,
            Some("https://opencode.ai/inference/v1/models")
        );
        assert!(zen.public_models && zen.exclude_free);
        let go = endpoint_for_env("OPENCODE_GO_API_KEY");
        assert_eq!(
            go.default_base_url,
            "https://opencode.ai/inference/go/openai/v1"
        );
        assert_eq!(
            go.models_url,
            Some("https://opencode.ai/inference/go/v1/models")
        );
        assert_eq!(static_key_env("OPENCODE_GO_API_KEY"), "OPENCODE_API_KEY");
        assert_eq!(static_key_env("OTRO"), "KITSUNE_API_KEY");
        let ep = endpoint_for_env("ANTHROPIC_API_KEY");
        assert_eq!(ep.kind, ProviderKind::Anthropic);

        let cred = ProviderCredential::new("OPENCODE_GO_API_KEY", "OpenCode Go");
        let base = effective_base_url(&cred);
        assert_eq!(
            models_url_for(&cred, &go, &base),
            "https://opencode.ai/inference/go/v1/models"
        );
        let mut custom = cred.clone();
        custom.base_url = "http://localhost:9999/v1".into();
        assert_eq!(
            models_url_for(&custom, &go, "http://localhost:9999/v1"),
            "http://localhost:9999/v1/models"
        );
    }

    #[test]
    fn endpoints_de_nuevos_proveedores_compatibles_openai() {
        for (env, base_url, base_env) in [
            (
                "GROQ_API_KEY",
                "https://api.groq.com/openai/v1",
                "GROQ_BASE_URL",
            ),
            (
                "DEEPSEEK_API_KEY",
                "https://api.deepseek.com/v1",
                "DEEPSEEK_BASE_URL",
            ),
            (
                "MISTRAL_API_KEY",
                "https://api.mistral.ai/v1",
                "MISTRAL_BASE_URL",
            ),
            ("XAI_API_KEY", "https://api.x.ai/v1", "XAI_BASE_URL"),
            (
                "TOGETHER_API_KEY",
                "https://api.together.xyz/v1",
                "TOGETHER_BASE_URL",
            ),
            (
                "FIREWORKS_API_KEY",
                "https://api.fireworks.ai/inference/v1",
                "FIREWORKS_BASE_URL",
            ),
        ] {
            let ep = endpoint_for_env(env);
            assert_eq!(ep.kind, ProviderKind::OpenAiCompatible, "{env}");
            assert_eq!(ep.default_base_url, base_url, "{env}");
            assert_eq!(ep.base_env, base_env, "{env}");
            assert!(!ep.public_models, "{env}");
            assert!(ep.models_url.is_none(), "{env}");
            assert!(!ep.exclude_free, "{env}");
            assert_eq!(static_key_env(env), env, "{env}");
        }
        assert_eq!(static_key_env("OPENCODE_API_KEY"), "OPENCODE_API_KEY");
        assert_eq!(static_key_env("OPENCODE_GO_API_KEY"), "OPENCODE_API_KEY");
        assert_eq!(static_key_env("DESCONOCIDO"), "KITSUNE_API_KEY");
    }

    #[tokio::test]
    #[ignore = "requiere red"]
    async fn live_opencode_zen_y_go_listan_modelos_de_pago() {
        for (env, label, min) in [
            ("OPENCODE_API_KEY", "OpenCode Zen", 40usize),
            ("OPENCODE_GO_API_KEY", "OpenCode Go", 20usize),
        ] {
            let cred = ProviderCredential::new(env, label);
            let models = fetch_provider_models(&cred)
                .await
                .unwrap_or_else(|e| panic!("{label}: {e}"));
            println!(
                "{label}: {} modelos; muestra: {:?}",
                models.len(),
                models
                    .iter()
                    .take(3)
                    .map(|m| (&m.id, m.context_window, m.input_per_m))
                    .collect::<Vec<_>>()
            );
            assert!(models.len() >= min, "{label} devolvió {}", models.len());
            assert!(models.iter().all(|m| !m.id.contains("-free")));
            assert!(models.iter().any(|m| m.output_per_m > 0.0));
            assert!(
                models
                    .iter()
                    .all(|m| m.base_url_env == endpoint_for_env(env).base_env)
            );
        }
    }

    #[test]
    fn spec_de_provider_conserva_proveedor_y_base() {
        let cred = ProviderCredential::new("NVIDIA_API_KEY", "NVIDIA NIM");
        let spec = spec_for_provider(&cred, "nvidia/nemotron-3.5-lightning-30b-a3b");
        assert_eq!(spec.provider_label, "NVIDIA NIM");
        assert_eq!(spec.key_env, "NVIDIA_API_KEY");
        assert_eq!(spec.default_base_url, "https://integrate.api.nvidia.com/v1");
        assert_eq!(spec.kind, ProviderKind::OpenAiCompatible);
        let claude = ProviderCredential::new("ANTHROPIC_API_KEY", "Anthropic");
        let spec = spec_for_provider(&claude, "claude-opus-4-1");
        assert_eq!(spec.kind, ProviderKind::Anthropic);
        assert_eq!(
            spec.context_window, 0,
            "sin caché ni límite explícito la ventana es desconocida"
        );
    }
}
