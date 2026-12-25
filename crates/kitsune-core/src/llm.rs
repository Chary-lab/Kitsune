//! Conector universal con streaming (H1: proveedor de eco local).
//!
//! En H3 se añaden los clientes OpenAI-compatible y Anthropic con SSE. Las
//! claves viven solo en este módulo y nunca se pasan a herramientas.

use std::collections::{BTreeMap, VecDeque};
use std::io::BufRead;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::models_cache::{self, ModelsCache};
pub use crate::providers::ThinkingEffort;
use crate::providers::{self, ProvidersStore};
use crate::Paths;

/// Error tipificado del proveedor LLM.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LlmError {
    #[error("proveedor no configurado")]
    NotConfigured,
    #[error("error de red: {0}")]
    Network(String),
    #[error("respuesta inválida: {0}")]
    InvalidResponse(String),
}

/// Política de reintentos ante fallos transitorios del proveedor (429, 408,
/// 5xx y errores de red). Se configura con `KITSUNE_LLM_RETRIES` (0..=8, por
/// defecto 2), `KITSUNE_RETRY_BASE_MS` (10..=10 000, por defecto 500) y
/// `KITSUNE_RETRY_MAX_MS` (100..=120 000, por defecto 15 000).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    pub max_retries: u32,
    pub base_ms: u64,
    pub max_delay_ms: u64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: 2,
            base_ms: 500,
            max_delay_ms: 15_000,
        }
    }
}

impl RetryPolicy {
    pub fn from_env() -> Self {
        let mut policy = Self::default();
        if let Ok(raw) = std::env::var("KITSUNE_LLM_RETRIES") {
            if let Ok(value) = raw.trim().parse::<u32>() {
                policy.max_retries = value.min(8);
            }
        }
        if let Ok(raw) = std::env::var("KITSUNE_RETRY_BASE_MS") {
            if let Ok(value) = raw.trim().parse::<u64>() {
                policy.base_ms = value.clamp(10, 10_000);
            }
        }
        if let Ok(raw) = std::env::var("KITSUNE_RETRY_MAX_MS") {
            if let Ok(value) = raw.trim().parse::<u64>() {
                policy.max_delay_ms = value.clamp(100, 120_000);
            }
        }
        policy
    }
}

/// ¿Merece la pena reintentar una respuesta HTTP con este estado?
pub fn is_transient_status(status: u16) -> bool {
    matches!(status, 408 | 409 | 425 | 429 | 500..=599)
}

/// Espera en milisegundos antes del reintento `attempt` (0-based): backoff
/// exponencial con tope, respetando `Retry-After` (en segundos) si existe.
pub fn retry_delay_ms(
    attempt: u32,
    base_ms: u64,
    max_delay_ms: u64,
    retry_after_secs: Option<u64>,
) -> u64 {
    let cap = max_delay_ms.max(base_ms);
    let exponential = base_ms.saturating_mul(1u64 << attempt.min(16));
    let wanted = match retry_after_secs {
        Some(secs) => secs.saturating_mul(1000).max(base_ms),
        None => exponential,
    };
    wanted.min(cap)
}

fn retry_after_secs(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    headers
        .get("retry-after")?
        .to_str()
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
}

/// Envía una petición y reintenta con backoff si la respuesta es transitoria
/// (429/5xx) o si falla la conexión. Devuelve la última respuesta recibida
/// (aunque sea de error) para que el llamador decida el mensaje final.
fn send_with_retry<F>(
    policy: RetryPolicy,
    mut send: F,
) -> Result<reqwest::blocking::Response, LlmError>
where
    F: FnMut() -> Result<reqwest::blocking::Response, reqwest::Error>,
{
    let mut attempt = 0u32;
    loop {
        match send() {
            Ok(response) => {
                if is_transient_status(response.status().as_u16()) && attempt < policy.max_retries {
                    let wait = retry_delay_ms(
                        attempt,
                        policy.base_ms,
                        policy.max_delay_ms,
                        retry_after_secs(response.headers()),
                    );
                    if wait > 0 {
                        std::thread::sleep(Duration::from_millis(wait));
                    }
                    attempt += 1;
                    continue;
                }
                return Ok(response);
            }
            Err(error) => {
                if attempt < policy.max_retries {
                    let wait = retry_delay_ms(attempt, policy.base_ms, policy.max_delay_ms, None);
                    if wait > 0 {
                        std::thread::sleep(Duration::from_millis(wait));
                    }
                    attempt += 1;
                    continue;
                }
                return Err(LlmError::Network(error.to_string()));
            }
        }
    }
}

/// Imagen adjunta a un mensaje de usuario (visión). Se transporta como data
/// URL/base64 y se traduce a `image_url` (OpenAI-compatible) o `image`
/// (Anthropic Messages) según el proveedor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageInput {
    pub media_type: String,
    pub data_base64: String,
    pub name: String,
}

impl ImageInput {
    /// Construye la parte OpenAI-compatible `image_url` con data URL.
    pub fn openai_part(&self) -> Value {
        json!({
            "type": "image_url",
            "image_url": {"url": format!("data:{};base64,{}", self.media_type, self.data_base64)}
        })
    }
}

/// Codificador Base64 estándar (sin dependencias) para data URLs de imagen.
pub fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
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

/// Tipo MIME de imagen a partir de la extensión (rutas o tokens).
pub fn image_media_type(path: &str) -> Option<&'static str> {
    let lower = path.trim().to_ascii_lowercase();
    let ext = lower.rsplit('.').next()?;
    match ext {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "gif" => Some("image/gif"),
        "bmp" => Some("image/bmp"),
        "svg" => Some("image/svg+xml"),
        _ => None,
    }
}

/// Lee una imagen de disco y la prepara como `ImageInput`.
pub fn image_input_from_path(path: &std::path::Path) -> Result<ImageInput, String> {
    let raw = path.to_string_lossy();
    let media_type = image_media_type(&raw)
        .ok_or_else(|| format!("Formato de imagen no soportado para visión: {raw}"))?;
    let bytes =
        std::fs::read(path).map_err(|error| format!("No se pudo leer la imagen: {error}"))?;
    if bytes.is_empty() {
        return Err("La imagen está vacía".to_string());
    }
    if bytes.len() > 16 * 1024 * 1024 {
        return Err("La imagen supera los 16 MB permitidos para visión".to_string());
    }
    let name = path
        .file_name()
        .map(|value| value.to_string_lossy().to_string())
        .unwrap_or_else(|| "imagen".to_string());
    Ok(ImageInput {
        media_type: media_type.to_string(),
        data_base64: base64_encode(&bytes),
        name,
    })
}

/// Tipo de fragmento emitido en vivo por un proveedor durante una llamada.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamDeltaKind {
    Reasoning,
    Text,
}

/// Contrato de un proveedor con bucle de herramientas (OpenAI-compatible o
/// Anthropic Messages). Lo implementan `OpenAiProvider`, `AnthropicProvider`
/// y el selector de entorno `AgentProvider`.
pub trait ToolChatProvider: Send + Sync {
    fn name(&self) -> &str;
    fn model(&self) -> &str;
    fn chat_with_tools(&self, messages: &[Value], tools: &[Value]) -> Result<ChatReply, LlmError>;

    /// Igual que `chat_with_tools`, pero notifica cada delta de razonamiento o
    /// texto en cuanto llega del stream SSE. La implementación por defecto
    /// mantiene compatibilidad con proveedores/mocks sin streaming real.
    fn chat_with_tools_stream(
        &self,
        messages: &[Value],
        tools: &[Value],
        on_delta: &mut dyn FnMut(StreamDeltaKind, &str),
    ) -> Result<ChatReply, LlmError> {
        let reply = self.chat_with_tools(messages, tools)?;
        for delta in split_chunks(&reply.reasoning, 48) {
            on_delta(StreamDeltaKind::Reasoning, &delta);
        }
        for delta in split_chunks(&reply.content, 48) {
            on_delta(StreamDeltaKind::Text, &delta);
        }
        Ok(reply)
    }
}

impl<T: ToolChatProvider + ?Sized> ToolChatProvider for std::sync::Arc<T> {
    fn name(&self) -> &str {
        (**self).name()
    }

    fn model(&self) -> &str {
        (**self).model()
    }

    fn chat_with_tools(&self, messages: &[Value], tools: &[Value]) -> Result<ChatReply, LlmError> {
        (**self).chat_with_tools(messages, tools)
    }

    fn chat_with_tools_stream(
        &self,
        messages: &[Value],
        tools: &[Value],
        on_delta: &mut dyn FnMut(StreamDeltaKind, &str),
    ) -> Result<ChatReply, LlmError> {
        (**self).chat_with_tools_stream(messages, tools, on_delta)
    }
}

impl<T: ToolChatProvider + ?Sized> ToolChatProvider for Box<T> {
    fn name(&self) -> &str {
        (**self).name()
    }

    fn model(&self) -> &str {
        (**self).model()
    }

    fn chat_with_tools(&self, messages: &[Value], tools: &[Value]) -> Result<ChatReply, LlmError> {
        (**self).chat_with_tools(messages, tools)
    }

    fn chat_with_tools_stream(
        &self,
        messages: &[Value],
        tools: &[Value],
        on_delta: &mut dyn FnMut(StreamDeltaKind, &str),
    ) -> Result<ChatReply, LlmError> {
        (**self).chat_with_tools_stream(messages, tools, on_delta)
    }
}

/// Contrato mínimo de un proveedor con streaming.
pub trait Provider: Send + Sync {
    fn name(&self) -> &str;
    fn model(&self) -> &str;
    /// Devuelve los trozos de texto del turno (simula los deltas del stream).
    fn stream_turn(&self, prompt: &str) -> Result<Vec<String>, LlmError>;
}

/// Proveedor local de eco para H1 y pruebas sin red.
#[derive(Debug, Clone)]
pub struct EchoProvider {
    model: String,
}

impl Default for EchoProvider {
    fn default() -> Self {
        Self::new("echo")
    }
}

impl EchoProvider {
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            model: model.into(),
        }
    }
}

impl Provider for EchoProvider {
    fn name(&self) -> &str {
        "local"
    }

    fn model(&self) -> &str {
        &self.model
    }

    fn stream_turn(&self, prompt: &str) -> Result<Vec<String>, LlmError> {
        Ok(split_chunks(&format!("eco: {prompt}"), 12))
    }
}

impl ToolChatProvider for EchoProvider {
    fn name(&self) -> &str {
        "local"
    }

    fn model(&self) -> &str {
        &self.model
    }

    fn chat_with_tools(&self, messages: &[Value], _tools: &[Value]) -> Result<ChatReply, LlmError> {
        let last = messages
            .iter()
            .rev()
            .find(|message| message.get("role").and_then(|v| v.as_str()) == Some("user"))
            .and_then(|message| message.get("content"))
            .map(|content| content_to_text(Some(content)))
            .unwrap_or_default();
        Ok(ChatReply {
            content: format!("eco: {last}"),
            reasoning: String::new(),
            tool_calls: Vec::new(),
            input_tokens: 0,
            output_tokens: 0,
            cached_tokens: 0,
        })
    }
}

/// Trocea `text` en fragmentos de como máximo `max_chars` caracteres.
pub fn split_chunks(text: &str, max_chars: usize) -> Vec<String> {
    if max_chars == 0 || text.is_empty() {
        return if text.is_empty() {
            Vec::new()
        } else {
            vec![text.to_string()]
        };
    }
    let mut chunks = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        current.push(ch);
        if current.chars().count() >= max_chars {
            chunks.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// Proveedor OpenAI-compatible con streaming SSE (claves solo aquí).
pub struct OpenAiProvider {
    base_url: String,
    api_key: String,
    model: String,
    thinking: ThinkingEffort,
    label: Option<String>,
    agent: reqwest::blocking::Client,
}

impl OpenAiProvider {
    pub fn new(
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        model: impl Into<String>,
    ) -> Self {
        Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            api_key: api_key.into(),
            model: model.into(),
            thinking: ThinkingEffort::Off,
            label: None,
            agent: reqwest::blocking::Client::builder()
                .timeout(Duration::from_secs(180))
                .build()
                .unwrap_or_else(|_| reqwest::blocking::Client::new()),
        }
    }

    /// Fija el nivel de esfuerzo de razonamiento para este proveedor.
    pub fn with_thinking(mut self, thinking: ThinkingEffort) -> Self {
        self.thinking = thinking;
        self
    }

    /// Fija el nombre visible del proveedor (útil para `custom`).
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.label = Some(name.into());
        self
    }

    pub fn thinking(&self) -> ThinkingEffort {
        self.thinking
    }

    fn resolved_name(&self) -> &str {
        if let Some(label) = &self.label {
            return label.as_str();
        }
        if self.base_url.contains("nvidia") {
            "nvidia"
        } else if self.base_url.contains("kilo") {
            "kilo"
        } else {
            "openai"
        }
    }

    /// OpenAI primero; si no hay `OPENAI_API_KEY`, acepta `NVIDIA_API_KEY`
    /// (NVIDIA NIM es OpenAI-compatible: `NVIDIA_BASE_URL` o
    /// `OPENAI_BASE_URL`; por defecto `https://integrate.api.nvidia.com/v1`).
    pub fn from_env() -> Option<Self> {
        let model_env = env_nonempty("KITSUNE_MODEL");
        if let Some(api_key) = env_nonempty("OPENAI_API_KEY") {
            let base = env_nonempty("OPENAI_BASE_URL")
                .unwrap_or_else(|| "https://api.openai.com/v1".to_string());
            let model = model_env.unwrap_or_else(|| "gpt-4o-mini".to_string());
            return Some(Self::new(base, api_key, model));
        }
        if let Some(api_key) = env_nonempty("NVIDIA_API_KEY") {
            let base = env_nonempty("NVIDIA_BASE_URL")
                .or_else(|| env_nonempty("OPENAI_BASE_URL"))
                .unwrap_or_else(|| "https://integrate.api.nvidia.com/v1".to_string());
            let model =
                model_env.unwrap_or_else(|| "nvidia/nemotron-3.5-lightning-30b-a3b".to_string());
            return Some(Self::new(base, api_key, model));
        }
        if let Some(api_key) = env_nonempty("KILO_API_KEY") {
            let base = env_nonempty("KILO_BASE_URL")
                .unwrap_or_else(|| "https://api.kilo.ai/api/gateway".to_string());
            let model = model_env.unwrap_or_else(|| "kilo/auto".to_string());
            return Some(Self::new(base, api_key, model));
        }
        None
    }
}

/// Variable de entorno no vacía (sin recortar el valor).
fn env_nonempty(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .filter(|value| !value.trim().is_empty())
}

/// Extrae el delta de texto de una línea SSE de chat completions.
pub fn parse_openai_delta(line: &str) -> Option<String> {
    let data = line.strip_prefix("data:")?.trim();
    if data == "[DONE]" || data.is_empty() {
        return None;
    }
    let value: Value = serde_json::from_str(data).ok()?;
    value
        .pointer("/choices/0/delta/content")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

impl Provider for OpenAiProvider {
    fn name(&self) -> &str {
        self.resolved_name()
    }
    fn model(&self) -> &str {
        &self.model
    }
    fn stream_turn(&self, prompt: &str) -> Result<Vec<String>, LlmError> {
        let url = format!("{}/chat/completions", self.base_url);
        let mut body = json!({
            "model": self.model,
            "stream": true,
            "messages": [
                {"role": "system", "content": "Eres Kitsune, un agente de código directo. Responde en español."},
                {"role": "user", "content": prompt}
            ]
        });
        apply_openai_reasoning(&mut body, self.resolved_name(), &self.model, self.thinking);
        let response = send_with_retry(RetryPolicy::from_env(), || {
            self.agent
                .post(&url)
                .bearer_auth(&self.api_key)
                .json(&body)
                .send()
        })?;
        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().unwrap_or_default();
            return Err(LlmError::InvalidResponse(format!(
                "HTTP {status}: {}",
                text.chars().take(300).collect::<String>()
            )));
        }
        let mut chunks = Vec::new();
        let reader = std::io::BufReader::new(response);
        for line in reader.lines() {
            let line = line.map_err(|e| LlmError::Network(e.to_string()))?;
            if let Some(delta) = parse_openai_delta(&line) {
                if !delta.is_empty() {
                    chunks.push(delta);
                }
            }
        }
        if chunks.is_empty() {
            return Err(LlmError::InvalidResponse("respuesta SSE vacía".to_string()));
        }
        Ok(chunks)
    }
}

impl ToolChatProvider for OpenAiProvider {
    fn name(&self) -> &str {
        self.resolved_name()
    }

    fn model(&self) -> &str {
        &self.model
    }

    fn chat_with_tools(&self, messages: &[Value], tools: &[Value]) -> Result<ChatReply, LlmError> {
        openai_chat_with_tools(self, messages, tools)
    }

    fn chat_with_tools_stream(
        &self,
        messages: &[Value],
        tools: &[Value],
        on_delta: &mut dyn FnMut(StreamDeltaKind, &str),
    ) -> Result<ChatReply, LlmError> {
        openai_chat_with_tools_stream(self, messages, tools, on_delta)
    }
}

/// Proveedor Anthropic Messages API con streaming SSE y herramientas
/// (`tool_use` / `tool_result`).
pub struct AnthropicProvider {
    base_url: String,
    api_key: String,
    model: String,
    thinking: ThinkingEffort,
    agent: reqwest::blocking::Client,
}

impl AnthropicProvider {
    pub fn new(
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        model: impl Into<String>,
    ) -> Self {
        Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            api_key: api_key.into(),
            model: model.into(),
            thinking: ThinkingEffort::Off,
            agent: reqwest::blocking::Client::builder()
                .timeout(Duration::from_secs(180))
                .build()
                .unwrap_or_else(|_| reqwest::blocking::Client::new()),
        }
    }

    pub fn with_thinking(mut self, thinking: ThinkingEffort) -> Self {
        self.thinking = thinking;
        self
    }

    pub fn thinking(&self) -> ThinkingEffort {
        self.thinking
    }

    pub fn from_env() -> Option<Self> {
        anthropic_provider_for(None)
    }
}

/// Proveedor Anthropic si hay clave guardada o en entorno, con un modelo
/// opcional que sustituye al configurado.
pub fn anthropic_provider_for(model_override: Option<&str>) -> Option<AnthropicProvider> {
    let paths = Paths::from_env();
    let store = ProvidersStore::load(&paths);
    let cache = ModelsCache::load(&paths);
    let model = model_override
        .map(str::to_string)
        .unwrap_or_else(|| store.effective_model("anthropic"));
    let effort = cache.effective_thinking("anthropic", &model, store.thinking);
    anthropic_from_store(&store, model_override, effort)
}

fn anthropic_from_store(
    store: &ProvidersStore,
    model_override: Option<&str>,
    thinking: ThinkingEffort,
) -> Option<AnthropicProvider> {
    let api_key = store.effective_api_key("anthropic");
    if api_key.trim().is_empty() {
        return None;
    }
    let base = store.effective_base_url("anthropic");
    let model = model_override
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| store.effective_model("anthropic"));
    Some(AnthropicProvider::new(base, api_key, model).with_thinking(thinking))
}

/// Ajusta el cuerpo de una petición OpenAI-compatible según el nivel de
/// razonamiento y las peculiaridades de DeepSeek / NVIDIA NIM.
pub fn apply_openai_reasoning(
    body: &mut Value,
    provider_name: &str,
    model: &str,
    effort: ThinkingEffort,
) {
    let model_lower = model.to_ascii_lowercase();
    let provider_lower = provider_name.to_ascii_lowercase();
    if effort == ThinkingEffort::Off || models_cache::is_reasoning_unsupported(provider_name, model)
    {
        return;
    }
    let Some(reasoning) = effort.api_effort() else {
        return;
    };
    let is_deepseek = model_lower.contains("deepseek");
    let is_nemotron = model_lower.contains("nemotron")
        || provider_lower.contains("nvidia")
        || provider_lower.contains("nim");
    let is_reasoning_model = model_lower.contains("o1")
        || model_lower.contains("o3")
        || model_lower.contains("o4")
        || model_lower.contains("gpt-5")
        || model_lower.contains("gpt-6")
        || model_lower.contains("reasoner")
        || model_lower.contains("thinking")
        || model_lower.contains("r1")
        || model_lower.contains("qwen3")
        || model_lower.contains("claude")
        || model_lower.contains("gemini");
    let is_custom = provider_lower.contains("custom") || provider_lower.is_empty();
    if is_deepseek {
        body["thinking"] = json!({"type": "enabled"});
    }
    if is_nemotron {
        // NVIDIA NIM / Nemotron admiten el template de pensamiento por kwargs.
        body["chat_template_kwargs"] = json!({
            "thinking": true,
            "enable_thinking": true,
            "low_effort": effort == ThinkingEffort::Low
        });
    }
    if is_reasoning_model || is_deepseek || is_nemotron || is_custom {
        body["reasoning_effort"] = Value::String(reasoning.to_string());
    }
}

/// Ajusta el cuerpo Anthropic Messages con `thinking.budget_tokens` cuando el
/// razonamiento está activo, garantizando `max_tokens > budget_tokens`.
pub fn apply_anthropic_thinking(
    body: &mut Value,
    provider_name: &str,
    model: &str,
    effort: ThinkingEffort,
) {
    if models_cache::is_reasoning_unsupported(provider_name, model) {
        return;
    }
    let Some(budget) = effort.anthropic_budget() else {
        return;
    };
    body["thinking"] = json!({
        "type": "enabled",
        "budget_tokens": budget
    });
    let max_tokens = body
        .get("max_tokens")
        .and_then(|value| value.as_u64())
        .unwrap_or(8192)
        .max(budget + 4096);
    body["max_tokens"] = json!(max_tokens);
}

/// Extrae el delta de texto de una línea SSE de Anthropic.
pub fn parse_anthropic_delta(line: &str) -> Option<String> {
    let data = line.strip_prefix("data:")?.trim();
    if data.is_empty() {
        return None;
    }
    let value: Value = serde_json::from_str(data).ok()?;
    if value.get("type").and_then(|v| v.as_str()) != Some("content_block_delta") {
        return None;
    }
    value
        .pointer("/delta/text")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

impl Provider for AnthropicProvider {
    fn name(&self) -> &str {
        "anthropic"
    }
    fn model(&self) -> &str {
        &self.model
    }
    fn stream_turn(&self, prompt: &str) -> Result<Vec<String>, LlmError> {
        let url = format!("{}/v1/messages", self.base_url);
        let mut body = json!({
            "model": self.model,
            "max_tokens": 4096,
            "stream": true,
            "system": "Eres Kitsune, un agente de código directo. Responde en español.",
            "messages": [{"role": "user", "content": prompt}]
        });
        apply_anthropic_prompt_cache(&mut body);
        let response = self
            .agent
            .post(&url)
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", "2023-06-01")
            .json(&body)
            .send()
            .map_err(|e| LlmError::Network(e.to_string()))?;
        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().unwrap_or_default();
            return Err(LlmError::InvalidResponse(format!(
                "HTTP {status}: {}",
                text.chars().take(300).collect::<String>()
            )));
        }
        let mut chunks = Vec::new();
        let reader = std::io::BufReader::new(response);
        for line in reader.lines() {
            let line = line.map_err(|e| LlmError::Network(e.to_string()))?;
            if let Some(delta) = parse_anthropic_delta(&line) {
                if !delta.is_empty() {
                    chunks.push(delta);
                }
            }
        }
        if chunks.is_empty() {
            return Err(LlmError::InvalidResponse("respuesta SSE vacía".to_string()));
        }
        Ok(chunks)
    }
}

/// Llamada a herramienta devuelta por el modelo.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

/// Respuesta de chat con posibles tool-calls, razonamiento y consumo informado.
#[derive(Debug, Clone, Default)]
pub struct ChatReply {
    pub content: String,
    /// Cadena de razonamiento opcional (`reasoning_content` / `reasoning`
    /// de proveedores OpenAI-compatible como DeepSeek o NVIDIA NIM).
    pub reasoning: String,
    pub tool_calls: Vec<ToolCall>,
    /// Tokens de prompt totales (en Anthropic incluye lectura/escritura de caché).
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Subconjunto de `input_tokens` servido desde la caché del proveedor
    /// (`prompt_tokens_details.cached_tokens`, `prompt_cache_hit_tokens` o
    /// `cache_read_input_tokens`). 0 si el proveedor no informa caché.
    pub cached_tokens: u64,
}

/// Extrae los tokens de prompt servidos desde caché de un objeto `usage`
/// (OpenAI, DeepSeek, gateways compatibles y Anthropic).
pub fn cached_tokens_from_usage(usage: &Value) -> u64 {
    usage
        .pointer("/prompt_tokens_details/cached_tokens")
        .and_then(|v| v.as_u64())
        .or_else(|| {
            usage
                .get("prompt_cache_hit_tokens")
                .and_then(|v| v.as_u64())
        })
        .or_else(|| usage.get("cached_tokens").and_then(|v| v.as_u64()))
        .or_else(|| {
            usage
                .get("cache_read_input_tokens")
                .and_then(|v| v.as_u64())
        })
        .unwrap_or(0)
}

/// Porcentaje de acierto de caché sobre tokens de prompt (0.0–100.0).
pub fn cache_hit_percent(cached_tokens: u64, input_tokens: u64) -> f64 {
    if input_tokens == 0 {
        0.0
    } else {
        (cached_tokens as f64 * 100.0 / input_tokens as f64).clamp(0.0, 100.0)
    }
}

fn text_snippet(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// Convierte `content` (string, array de partes o null) a texto plano.
fn content_to_text(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| {
                if part.get("type").and_then(|v| v.as_str()) == Some("image_url") {
                    return Some("[imagen adjunta]".to_string());
                }
                if part.get("type").and_then(|v| v.as_str()) == Some("image") {
                    return Some("[imagen adjunta]".to_string());
                }
                match part {
                    Value::String(text) => Some(text.clone()),
                    _ => part
                        .get("text")
                        .and_then(|v| v.as_str())
                        .or_else(|| part.get("content").and_then(|v| v.as_str()))
                        .map(str::to_string),
                }
            })
            .collect::<Vec<_>>()
            .join(""),
        Some(Value::Object(map)) => map
            .get("text")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        _ => String::new(),
    }
}

/// Normaliza argumentos de herramienta: string JSON u objeto/array serializado.
fn tool_arguments_to_string(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                "{}".to_string()
            } else {
                text.clone()
            }
        }
        Some(Value::Null) | None => "{}".to_string(),
        Some(other) => serde_json::to_string(other).unwrap_or_else(|_| "{}".to_string()),
    }
}

/// Nombres de herramienta declarados en el formato OpenAI (`function.name`).
fn openai_tool_names(tools: &[Value]) -> Vec<String> {
    tools
        .iter()
        .filter_map(|tool| {
            tool.pointer("/function/name")
                .or_else(|| tool.get("name"))
                .and_then(|value| value.as_str())
                .map(str::to_string)
        })
        .collect()
}

/// Chat OpenAI-compatible con herramientas (bucle de herramientas).
///
/// Aunque se solicita `stream: false`, tolera respuestas SSE (algunos
/// gateways/NIM pueden emitirlas) y recupera tool-calls cuando el modelo
/// (p. ej. Nemotron) expresa la intención como JSON/texto en `content` o
/// `reasoning_content` en lugar de en `tool_calls`.
/// ¿La API rechazó los parámetros de razonamiento con un 400 explicable?
pub fn is_reasoning_rejection(status: u16, body: &str) -> bool {
    if status != 400 {
        return false;
    }
    let lower = body.to_ascii_lowercase();
    let mentions_param = [
        "reasoning_effort",
        "reasoning",
        "thinking",
        "chat_template_kwargs",
        "effort",
    ]
    .iter()
    .any(|needle| lower.contains(needle));
    let mentions_reject = [
        "unsupported",
        "not supported",
        "does not support",
        "unrecognized",
        "unknown",
        "unexpected",
        "extra_forbidden",
        "invalid",
        "not allowed",
        "no soportado",
    ]
    .iter()
    .any(|needle| lower.contains(needle));
    mentions_param && mentions_reject
}

pub fn openai_chat_with_tools(
    provider: &OpenAiProvider,
    messages: &[Value],
    tools: &[Value],
) -> Result<ChatReply, LlmError> {
    openai_chat_with_tools_retry(provider, messages, tools, RetryPolicy::from_env())
}

/// Como `openai_chat_with_tools`, con política de reintentos explícita.
pub fn openai_chat_with_tools_retry(
    provider: &OpenAiProvider,
    messages: &[Value],
    tools: &[Value],
    policy: RetryPolicy,
) -> Result<ChatReply, LlmError> {
    let url = format!("{}/chat/completions", provider.base_url);
    let provider_name = provider.resolved_name().to_string();
    let mut use_reasoning = provider.thinking != ThinkingEffort::Off
        && !models_cache::is_reasoning_unsupported(&provider_name, &provider.model);
    for attempt in 0..2 {
        let mut body = json!({
            "model": provider.model,
            "messages": messages,
            "tools": tools,
            "tool_choice": "auto",
            "stream": false
        });
        if use_reasoning {
            apply_openai_reasoning(
                &mut body,
                &provider_name,
                &provider.model,
                provider.thinking,
            );
        }
        let response = send_with_retry(policy, || {
            provider
                .agent
                .post(&url)
                .bearer_auth(&provider.api_key)
                .json(&body)
                .send()
        })?;
        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().unwrap_or_default();
            if attempt == 0 && use_reasoning && is_reasoning_rejection(status.as_u16(), &text) {
                models_cache::mark_reasoning_unsupported(&provider_name, &provider.model);
                use_reasoning = false;
                continue;
            }
            return Err(LlmError::InvalidResponse(format!(
                "HTTP {status}: {}",
                text.chars().take(300).collect::<String>()
            )));
        }
        let raw = response
            .text()
            .map_err(|e| LlmError::Network(e.to_string()))?;
        let looks_sse = raw
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .map(|line| line.starts_with("data:"))
            .unwrap_or(false);
        let mut reply = if looks_sse {
            parse_openai_stream(&raw)?
        } else {
            let value: Value = serde_json::from_str(&raw).map_err(|e| {
                LlmError::InvalidResponse(format!(
                    "respuesta JSON inválida: {e} ({})",
                    text_snippet(&raw, 200)
                ))
            })?;
            parse_openai_chat_response(&value)?
        };
        recover_tool_calls_from_text(&mut reply, &openai_tool_names(tools));
        return Ok(reply);
    }
    Err(LlmError::InvalidResponse(
        "el proveedor rechazó la petición incluso sin razonamiento".to_string(),
    ))
}

/// Chat OpenAI-compatible con herramientas y streaming SSE real: emite
/// `reasoning_content` y `content` en cuanto llegan los chunks. Tolera
/// proveedores que responden JSON plano (sin SSE) aunque se pidiera stream.
/// Si el proveedor rechaza `reasoning_effort`/`thinking` con 400, reintenta
/// automáticamente sin razonamiento y cachea el modelo como no soportado.
pub fn openai_chat_with_tools_stream(
    provider: &OpenAiProvider,
    messages: &[Value],
    tools: &[Value],
    on_delta: &mut dyn FnMut(StreamDeltaKind, &str),
) -> Result<ChatReply, LlmError> {
    openai_chat_with_tools_stream_retry(
        provider,
        messages,
        tools,
        on_delta,
        RetryPolicy::from_env(),
    )
}

/// Como `openai_chat_with_tools_stream`, con política de reintentos explícita.
pub fn openai_chat_with_tools_stream_retry(
    provider: &OpenAiProvider,
    messages: &[Value],
    tools: &[Value],
    on_delta: &mut dyn FnMut(StreamDeltaKind, &str),
    policy: RetryPolicy,
) -> Result<ChatReply, LlmError> {
    let url = format!("{}/chat/completions", provider.base_url);
    let provider_name = provider.resolved_name().to_string();
    let mut use_reasoning = provider.thinking != ThinkingEffort::Off
        && !models_cache::is_reasoning_unsupported(&provider_name, &provider.model);
    for attempt in 0..2 {
        let mut body = json!({
            "model": provider.model,
            "messages": messages,
            "tools": tools,
            "tool_choice": "auto",
            "stream": true
        });
        if use_reasoning {
            apply_openai_reasoning(
                &mut body,
                &provider_name,
                &provider.model,
                provider.thinking,
            );
        }
        let response = send_with_retry(policy, || {
            provider
                .agent
                .post(&url)
                .bearer_auth(&provider.api_key)
                .json(&body)
                .send()
        })?;
        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().unwrap_or_default();
            if attempt == 0 && use_reasoning && is_reasoning_rejection(status.as_u16(), &text) {
                models_cache::mark_reasoning_unsupported(&provider_name, &provider.model);
                use_reasoning = false;
                continue;
            }
            return Err(LlmError::InvalidResponse(format!(
                "HTTP {status}: {}",
                text.chars().take(300).collect::<String>()
            )));
        }
        let mut reader = std::io::BufReader::new(response);
        let mut accumulator = OpenAiStreamAccumulator::default();
        let mut line = String::new();
        let mut raw_json = String::new();
        let mut first = true;
        loop {
            line.clear();
            let read = reader
                .read_line(&mut line)
                .map_err(|e| LlmError::Network(e.to_string()))?;
            if read == 0 {
                break;
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if first {
                first = false;
                if trimmed.starts_with('{') || trimmed.starts_with('[') {
                    raw_json.push_str(&line);
                    loop {
                        line.clear();
                        let read = reader
                            .read_line(&mut line)
                            .map_err(|e| LlmError::Network(e.to_string()))?;
                        if read == 0 {
                            break;
                        }
                        raw_json.push_str(&line);
                    }
                    break;
                }
            }
            if trimmed.starts_with("data:") {
                accumulator.feed_line_streaming(trimmed, on_delta)?;
            } else if trimmed.starts_with('{') {
                raw_json.push_str(&line);
            }
        }
        let names = openai_tool_names(tools);
        if !raw_json.trim().is_empty() {
            let value: Value = serde_json::from_str(raw_json.trim()).map_err(|e| {
                LlmError::InvalidResponse(format!(
                    "respuesta JSON inválida: {e} ({})",
                    text_snippet(raw_json.trim(), 200)
                ))
            })?;
            let mut reply = parse_openai_chat_response(&value)?;
            recover_tool_calls_from_text(&mut reply, &names);
            for piece in split_chunks(&reply.reasoning, 48) {
                on_delta(StreamDeltaKind::Reasoning, &piece);
            }
            for piece in split_chunks(&reply.content, 48) {
                on_delta(StreamDeltaKind::Text, &piece);
            }
            return Ok(reply);
        }
        let mut reply = accumulator.finish();
        recover_tool_calls_from_text(&mut reply, &names);
        if reply.content.is_empty() && reply.reasoning.is_empty() && reply.tool_calls.is_empty() {
            return Err(LlmError::InvalidResponse(
                "respuesta SSE vacía del proveedor OpenAI-compatible".to_string(),
            ));
        }
        return Ok(reply);
    }
    Err(LlmError::InvalidResponse(
        "el proveedor rechazó la petición incluso sin razonamiento".to_string(),
    ))
}

/// Interpreta una respuesta JSON de chat completions (sin streaming).
///
/// Robusto frente a variantes de NVIDIA NIM / Nemotron: `content` en array
/// de partes, argumentos de herramienta como objeto JSON, `function_call`
/// legado y tool-calls sin `id`.
pub fn parse_openai_chat_response(value: &Value) -> Result<ChatReply, LlmError> {
    let message = value
        .pointer("/choices/0/message")
        .ok_or_else(|| LlmError::InvalidResponse("respuesta sin choices[0].message".to_string()))?;
    let content = content_to_text(message.get("content"));
    let reasoning = message
        .get("reasoning_content")
        .or_else(|| message.get("reasoning"))
        .map(|reasoning| content_to_text(Some(reasoning)))
        .unwrap_or_default();
    let mut tool_calls = Vec::new();
    if let Some(calls) = message.get("tool_calls").and_then(|v| v.as_array()) {
        for (index, call) in calls.iter().enumerate() {
            if let Some(parsed) = parse_tool_call_value(call, index + 1, None) {
                tool_calls.push(parsed);
            }
        }
    }
    if tool_calls.is_empty() {
        if let Some(call) = message.get("function_call") {
            if let Some(parsed) = parse_tool_call_value(call, 1, Some("call_legacy_1".to_string()))
            {
                tool_calls.push(parsed);
            }
        }
    }
    let input_tokens = value
        .pointer("/usage/prompt_tokens")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let output_tokens = value
        .pointer("/usage/completion_tokens")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let cached_tokens = value
        .pointer("/usage")
        .map(cached_tokens_from_usage)
        .unwrap_or(0);
    Ok(ChatReply {
        content,
        reasoning,
        tool_calls,
        input_tokens,
        output_tokens,
        cached_tokens,
    })
}

/// Interpreta un elemento de tool-call (formato OpenAI `function`, plano o
/// legado `function_call`).
fn parse_tool_call_value(
    call: &Value,
    index: usize,
    forced_id: Option<String>,
) -> Option<ToolCall> {
    let function = call.get("function").unwrap_or(call);
    let name = function
        .get("name")
        .and_then(|v| v.as_str())
        .or_else(|| call.get("name").and_then(|v| v.as_str()))
        .or_else(|| call.get("tool").and_then(|v| v.as_str()))?
        .trim()
        .to_string();
    if name.is_empty() {
        return None;
    }
    let id = forced_id
        .or_else(|| {
            call.get("id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_else(|| format!("call_auto_{index}"));
    let arguments = tool_arguments_to_string(
        function
            .get("arguments")
            .or_else(|| function.get("input"))
            .or_else(|| function.get("parameters"))
            .or_else(|| function.get("args"))
            .or_else(|| call.get("arguments"))
            .or_else(|| call.get("input")),
    );
    Some(ToolCall {
        id,
        name,
        arguments,
    })
}

#[derive(Debug, Default)]
struct OpenAiToolDelta {
    id: String,
    name: String,
    arguments: String,
}

/// Acumulador de chunks SSE OpenAI-compatibles (texto, razonamiento y
/// `tool_calls` incrementales con `index`).
#[derive(Debug, Default)]
pub struct OpenAiStreamAccumulator {
    pub content: String,
    pub reasoning: String,
    tool_calls: BTreeMap<usize, OpenAiToolDelta>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
}

impl OpenAiStreamAccumulator {
    pub fn feed_line(&mut self, line: &str) -> Result<(), LlmError> {
        let mut noop = |_: StreamDeltaKind, _: &str| {};
        self.feed_line_streaming(line, &mut noop)
    }

    /// Procesa una línea SSE y emite cada delta de texto/razonamiento en vivo.
    pub fn feed_line_streaming(
        &mut self,
        line: &str,
        on_delta: &mut dyn FnMut(StreamDeltaKind, &str),
    ) -> Result<(), LlmError> {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix("data:") else {
            return Ok(());
        };
        let data = rest.trim();
        if data.is_empty() || data == "[DONE]" {
            return Ok(());
        }
        let Ok(value) = serde_json::from_str::<Value>(data) else {
            return Ok(());
        };
        self.feed_value_with(&value, on_delta)
    }

    pub fn feed_value(&mut self, value: &Value) -> Result<(), LlmError> {
        let mut noop = |_: StreamDeltaKind, _: &str| {};
        self.feed_value_with(value, &mut noop)
    }

    /// Procesa un evento JSON ya deserializado y notifica sus deltas.
    pub fn feed_value_streaming(
        &mut self,
        value: &Value,
        on_delta: &mut dyn FnMut(StreamDeltaKind, &str),
    ) -> Result<(), LlmError> {
        self.feed_value_with(value, on_delta)
    }

    fn feed_value_with(
        &mut self,
        value: &Value,
        on_delta: &mut dyn FnMut(StreamDeltaKind, &str),
    ) -> Result<(), LlmError> {
        if let Some(error) = value.get("error") {
            let message = error
                .get("message")
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .unwrap_or_else(|| error.to_string());
            return Err(LlmError::InvalidResponse(format!(
                "stream error: {message}"
            )));
        }
        if let Some(usage) = value.get("usage").filter(|v| v.is_object()) {
            if let Some(prompt) = usage.get("prompt_tokens").and_then(|v| v.as_u64()) {
                self.input_tokens = prompt;
            }
            if let Some(completion) = usage.get("completion_tokens").and_then(|v| v.as_u64()) {
                self.output_tokens = completion;
            }
            self.cached_tokens = self.cached_tokens.max(cached_tokens_from_usage(usage));
        }
        let delta = value.pointer("/choices/0/delta");
        if delta.is_none() {
            if let Ok(reply) = parse_openai_chat_response(value) {
                self.content.push_str(&reply.content);
                self.reasoning.push_str(&reply.reasoning);
                self.input_tokens = self.input_tokens.max(reply.input_tokens);
                self.output_tokens = self.output_tokens.max(reply.output_tokens);
                self.cached_tokens = self.cached_tokens.max(reply.cached_tokens);
                for piece in split_chunks(&reply.reasoning, 48) {
                    on_delta(StreamDeltaKind::Reasoning, &piece);
                }
                for piece in split_chunks(&reply.content, 48) {
                    on_delta(StreamDeltaKind::Text, &piece);
                }
                for (index, call) in reply.tool_calls.into_iter().enumerate() {
                    let entry = self.tool_calls.entry(index).or_default();
                    entry.id = call.id;
                    entry.name = call.name;
                    entry.arguments = call.arguments;
                }
            }
            return Ok(());
        }
        let delta = delta.unwrap_or(&Value::Null);
        let text = content_to_text(delta.get("content"));
        if !text.is_empty() {
            self.content.push_str(&text);
            on_delta(StreamDeltaKind::Text, &text);
        }
        let reasoning = delta
            .get("reasoning_content")
            .or_else(|| delta.get("reasoning"))
            .map(|value| content_to_text(Some(value)))
            .unwrap_or_default();
        if !reasoning.is_empty() {
            self.reasoning.push_str(&reasoning);
            on_delta(StreamDeltaKind::Reasoning, &reasoning);
        }
        if let Some(calls) = delta.get("tool_calls").and_then(|v| v.as_array()) {
            for (position, call) in calls.iter().enumerate() {
                let index = call
                    .get("index")
                    .and_then(|v| v.as_u64())
                    .map(|v| v as usize)
                    .unwrap_or(position);
                let entry = self.tool_calls.entry(index).or_default();
                if let Some(id) = call
                    .get("id")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                {
                    entry.id = id.to_string();
                }
                let function = call.get("function").unwrap_or(call);
                if let Some(name) = function.get("name").and_then(|v| v.as_str()) {
                    if !name.is_empty() {
                        entry.name.push_str(name);
                    }
                }
                if let Some(arguments) = function
                    .get("arguments")
                    .or_else(|| function.get("input"))
                    .or_else(|| call.get("arguments"))
                {
                    match arguments {
                        Value::String(text) => entry.arguments.push_str(text),
                        Value::Null => {}
                        other => {
                            if entry.arguments.trim().is_empty() {
                                entry.arguments = serde_json::to_string(other).unwrap_or_default();
                            }
                        }
                    }
                }
            }
        }
        if let Some(function_call) = delta.get("function_call") {
            let entry = self.tool_calls.entry(0).or_default();
            if entry.id.is_empty() {
                entry.id = "call_legacy_1".to_string();
            }
            if let Some(name) = function_call.get("name").and_then(|v| v.as_str()) {
                if !name.is_empty() {
                    entry.name.push_str(name);
                }
            }
            if let Some(arguments) = function_call.get("arguments") {
                match arguments {
                    Value::String(text) => entry.arguments.push_str(text),
                    Value::Null => {}
                    other => {
                        if entry.arguments.trim().is_empty() {
                            entry.arguments = serde_json::to_string(other).unwrap_or_default();
                        }
                    }
                }
            }
        }
        Ok(())
    }

    pub fn finish(self) -> ChatReply {
        let mut tool_calls = Vec::new();
        for (index, (_, delta)) in self.tool_calls.into_iter().enumerate() {
            if delta.name.trim().is_empty() {
                continue;
            }
            let arguments = if delta.arguments.trim().is_empty() {
                "{}".to_string()
            } else {
                delta.arguments
            };
            let id = if delta.id.trim().is_empty() {
                format!("call_auto_{}", index + 1)
            } else {
                delta.id
            };
            tool_calls.push(ToolCall {
                id,
                name: delta.name.trim().to_string(),
                arguments,
            });
        }
        ChatReply {
            content: self.content,
            reasoning: self.reasoning,
            tool_calls,
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            cached_tokens: self.cached_tokens,
        }
    }
}

/// Interpreta una respuesta SSE completa de chat completions.
pub fn parse_openai_stream(raw: &str) -> Result<ChatReply, LlmError> {
    let mut accumulator = OpenAiStreamAccumulator::default();
    for line in raw.lines() {
        accumulator.feed_line(line)?;
    }
    Ok(accumulator.finish())
}

/// Extrae tool-calls de texto libre/JSON (p. ej. salida de Nemotron con
/// `<tool_call>{...}</tool_call>` o un JSON de llamada en `content`).
/// Devuelve el texto restante y las llamadas reconocidas.
pub fn extract_tool_calls_from_content(
    content: &str,
    available: &[String],
) -> Option<(String, Vec<ToolCall>)> {
    let mut calls: Vec<ToolCall> = Vec::new();
    let mut counter = 0usize;

    // 1) Etiquetas `<tool_call> ... </tool_call>`.
    let lower = content.to_ascii_lowercase();
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut search_from = 0usize;
    while let Some(open_rel) = lower[search_from..].find("<tool_call>") {
        let open = search_from + open_rel;
        let inner_start = open + "<tool_call>".len();
        let Some(close_rel) = lower[inner_start..].find("</tool_call>") else {
            break;
        };
        let close = inner_start + close_rel;
        let inner = content[inner_start..close].trim();
        if let Ok(value) = serde_json::from_str::<Value>(inner) {
            calls.extend(parse_tool_calls_json(&value, available, &mut counter));
            spans.push((open, close + "</tool_call>".len()));
        }
        search_from = close + "</tool_call>".len();
    }
    if !calls.is_empty() {
        let mut rest = String::new();
        let mut cursor = 0usize;
        for (start, end) in spans {
            if start >= cursor {
                rest.push_str(&content[cursor..start]);
                cursor = end;
            }
        }
        rest.push_str(&content[cursor..]);
        return Some((rest.trim().to_string(), calls));
    }

    // 2) Bloque JSON completo (o cercado en ```).
    let trimmed = content.trim();
    let unwrapped = if trimmed.starts_with("```") {
        let after_fence = trimmed
            .find('\n')
            .map(|idx| &trimmed[idx + 1..])
            .unwrap_or("");
        let end = after_fence.rfind("```").unwrap_or(after_fence.len());
        after_fence[..end].trim()
    } else {
        trimmed
    };
    if let Ok(value) = serde_json::from_str::<Value>(unwrapped) {
        let parsed = parse_tool_calls_json(&value, available, &mut counter);
        if !parsed.is_empty() {
            return Some((String::new(), parsed));
        }
    }

    // 3) JSON de llamada al final de un texto (línea que empieza por `{`/`[`).
    let mut offset = 0usize;
    for line in content.split_inclusive('\n') {
        let line_trimmed = line.trim_start();
        if line_trimmed.starts_with('{') || line_trimmed.starts_with('[') {
            let start = offset + (line.len() - line_trimmed.len());
            let candidate = content[start..].trim();
            if let Ok(value) = serde_json::from_str::<Value>(candidate) {
                let parsed = parse_tool_calls_json(&value, available, &mut counter);
                if !parsed.is_empty() {
                    return Some((content[..start].trim().to_string(), parsed));
                }
            }
        }
        offset += line.len();
    }
    None
}

fn parse_tool_calls_json(
    value: &Value,
    available: &[String],
    counter: &mut usize,
) -> Vec<ToolCall> {
    match value {
        Value::Array(items) => items
            .iter()
            .filter_map(|item| parse_tool_call_from_json(item, available, counter))
            .collect(),
        Value::Object(map) => {
            if let Some(Value::Array(items)) = map.get("tool_calls").or_else(|| map.get("calls")) {
                return items
                    .iter()
                    .filter_map(|item| parse_tool_call_from_json(item, available, counter))
                    .collect();
            }
            parse_tool_call_from_json(value, available, counter)
                .into_iter()
                .collect()
        }
        _ => Vec::new(),
    }
}

fn parse_tool_call_from_json(
    value: &Value,
    available: &[String],
    counter: &mut usize,
) -> Option<ToolCall> {
    let candidate = value.get("function").unwrap_or(value);
    let name = candidate
        .get("name")
        .and_then(|v| v.as_str())
        .or_else(|| value.get("name").and_then(|v| v.as_str()))
        .or_else(|| value.get("tool").and_then(|v| v.as_str()))
        .or_else(|| value.get("tool_name").and_then(|v| v.as_str()))?
        .trim()
        .to_string();
    if name.is_empty() {
        return None;
    }
    if !available.is_empty() && !available.iter().any(|tool| tool == &name) {
        return None;
    }
    *counter += 1;
    let id = value
        .get("id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("call_auto_{counter}"));
    let arguments = tool_arguments_to_string(
        candidate
            .get("arguments")
            .or_else(|| candidate.get("input"))
            .or_else(|| candidate.get("parameters"))
            .or_else(|| candidate.get("args"))
            .or_else(|| value.get("arguments"))
            .or_else(|| value.get("input")),
    );
    Some(ToolCall {
        id,
        name,
        arguments,
    })
}

/// Recupera tool-calls cuando el modelo los deja en `content` o en
/// `reasoning_content` como texto/JSON (común en NVIDIA NIM / Nemotron).
fn recover_tool_calls_from_text(reply: &mut ChatReply, available: &[String]) {
    if !reply.tool_calls.is_empty() {
        return;
    }
    if let Some((rest, calls)) = extract_tool_calls_from_content(&reply.content, available) {
        if !calls.is_empty() {
            if rest.trim().is_empty() {
                reply.content.clear();
            } else {
                reply.content = rest;
            }
            reply.tool_calls = calls;
            return;
        }
    }
    if let Some((_, calls)) = extract_tool_calls_from_content(&reply.reasoning, available) {
        if !calls.is_empty() {
            reply.tool_calls = calls;
        }
    }
}

/// Extrae el delta de razonamiento de una línea SSE de chat completions.
pub fn parse_openai_reasoning_delta(line: &str) -> Option<String> {
    let data = line.strip_prefix("data:")?.trim();
    if data == "[DONE]" || data.is_empty() {
        return None;
    }
    let value: Value = serde_json::from_str(data).ok()?;
    value
        .pointer("/choices/0/delta/reasoning_content")
        .or_else(|| value.pointer("/choices/0/delta/reasoning"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

impl ToolChatProvider for AnthropicProvider {
    fn name(&self) -> &str {
        "anthropic"
    }

    fn model(&self) -> &str {
        &self.model
    }

    fn chat_with_tools(&self, messages: &[Value], tools: &[Value]) -> Result<ChatReply, LlmError> {
        anthropic_chat_with_tools(self, messages, tools)
    }

    fn chat_with_tools_stream(
        &self,
        messages: &[Value],
        tools: &[Value],
        on_delta: &mut dyn FnMut(StreamDeltaKind, &str),
    ) -> Result<ChatReply, LlmError> {
        anthropic_chat_with_tools_stream(self, messages, tools, on_delta)
    }
}

fn push_anthropic_message(out: &mut Vec<Value>, role: &str, blocks: Vec<Value>) {
    if blocks.is_empty() {
        return;
    }
    if let Some(last) = out.last_mut() {
        if last.get("role").and_then(|v| v.as_str()) == Some(role) {
            if let Some(content) = last.get_mut("content").and_then(|v| v.as_array_mut()) {
                content.extend(blocks);
                return;
            }
        }
    }
    out.push(json!({"role": role, "content": blocks}));
}

/// Convierte una parte de imagen OpenAI (`image_url` con data URL o URL) a un
/// bloque `image` de Anthropic Messages.
fn openai_image_part_to_anthropic(part: &Value) -> Option<Value> {
    let url = part
        .pointer("/image_url/url")
        .or_else(|| part.get("image_url"))
        .or_else(|| part.get("url"))
        .and_then(|value| value.as_str())?
        .trim();
    if let Some(rest) = url.strip_prefix("data:") {
        let (meta, data) = rest.split_once(',')?;
        let media_type = meta.split(';').next().unwrap_or("image/png").trim();
        return Some(json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": if media_type.is_empty() { "image/png" } else { media_type },
                "data": data
            }
        }));
    }
    if url.starts_with("http://") || url.starts_with("https://") {
        return Some(json!({
            "type": "image",
            "source": {"type": "url", "url": url}
        }));
    }
    None
}

fn openai_content_to_anthropic_blocks(value: Option<&Value>, kind: &str) -> Vec<Value> {
    match value {
        Some(Value::String(text)) => {
            if text.is_empty() {
                Vec::new()
            } else {
                vec![json!({"type": kind, "text": text})]
            }
        }
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| {
                let part_type = part.get("type").and_then(|v| v.as_str()).unwrap_or("");
                if part_type == "image_url" {
                    return openai_image_part_to_anthropic(part);
                }
                if part_type == "image" {
                    // Ya viene en formato Anthropic (source base64/url).
                    if part.get("source").is_some() {
                        return Some(part.clone());
                    }
                    return openai_image_part_to_anthropic(part);
                }
                if part_type == "text" {
                    let text = part.get("text").and_then(|v| v.as_str()).unwrap_or("");
                    if text.is_empty() {
                        return None;
                    }
                    return Some(json!({"type": kind, "text": text}));
                }
                if !part_type.is_empty() {
                    return Some(part.clone());
                }
                let text = content_to_text(Some(part));
                if text.is_empty() {
                    None
                } else {
                    Some(json!({"type": kind, "text": text}))
                }
            })
            .collect(),
        Some(other) if other.is_object() => {
            let text = content_to_text(Some(other));
            if text.is_empty() {
                Vec::new()
            } else {
                vec![json!({"type": kind, "text": text})]
            }
        }
        _ => Vec::new(),
    }
}

/// Convierte el historial OpenAI (system/user/assistant/tool) al formato de
/// Anthropic Messages: separa `system` y traduce `tool_calls` a bloques
/// `tool_use` y los mensajes `tool` a bloques `tool_result` (agrupados en un
/// único mensaje `user`).
pub fn anthropic_messages_from_openai(messages: &[Value]) -> (String, Vec<Value>) {
    let mut system_parts: Vec<String> = Vec::new();
    let mut out: Vec<Value> = Vec::new();
    let mut pending_tool_ids: VecDeque<String> = VecDeque::new();
    let mut fallback_counter = 0usize;

    for message in messages {
        let role = message.get("role").and_then(|v| v.as_str()).unwrap_or("");
        match role {
            "system" | "developer" => {
                let text = content_to_text(message.get("content"));
                if !text.trim().is_empty() {
                    system_parts.push(text);
                }
            }
            "user" => {
                let blocks = openai_content_to_anthropic_blocks(message.get("content"), "text");
                push_anthropic_message(&mut out, "user", blocks);
            }
            "assistant" => {
                let mut blocks: Vec<Value> = Vec::new();
                let text = content_to_text(message.get("content"));
                if !text.trim().is_empty() {
                    blocks.push(json!({"type": "text", "text": text}));
                }
                if let Some(calls) = message.get("tool_calls").and_then(|v| v.as_array()) {
                    for call in calls {
                        let function = call.get("function").unwrap_or(call);
                        let name = function
                            .get("name")
                            .and_then(|v| v.as_str())
                            .or_else(|| call.get("name").and_then(|v| v.as_str()))
                            .unwrap_or("")
                            .trim()
                            .to_string();
                        if name.is_empty() {
                            continue;
                        }
                        fallback_counter += 1;
                        let id = call
                            .get("id")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|id| !id.is_empty())
                            .map(str::to_string)
                            .unwrap_or_else(|| format!("toolu_{fallback_counter}"));
                        let raw_input = tool_arguments_to_string(
                            function
                                .get("arguments")
                                .or_else(|| function.get("input"))
                                .or_else(|| function.get("parameters"))
                                .or_else(|| call.get("arguments")),
                        );
                        let input: Value = serde_json::from_str(&raw_input)
                            .ok()
                            .filter(|value: &Value| value.is_object())
                            .unwrap_or_else(|| json!({}));
                        pending_tool_ids.push_back(id.clone());
                        blocks.push(json!({
                            "type": "tool_use",
                            "id": id,
                            "name": name,
                            "input": input
                        }));
                    }
                }
                push_anthropic_message(&mut out, "assistant", blocks);
            }
            "tool" | "function" => {
                let text = content_to_text(message.get("content"));
                let explicit_id = message
                    .get("tool_call_id")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                    .map(str::to_string);
                if let Some(id) = &explicit_id {
                    if let Some(position) = pending_tool_ids.iter().position(|item| item == id) {
                        pending_tool_ids.remove(position);
                    }
                }
                let id = explicit_id
                    .or_else(|| pending_tool_ids.pop_front())
                    .unwrap_or_else(|| format!("toolu_{}", out.len() + 1));
                let is_error = message
                    .get("is_error")
                    .and_then(|v| v.as_bool())
                    .unwrap_or_else(|| {
                        let trimmed = text.trim_start();
                        trimmed.starts_with("ERROR")
                            || trimmed.starts_with("DENEGADO")
                            || trimmed.starts_with("El usuario rechazó")
                    });
                let block = json!({
                    "type": "tool_result",
                    "tool_use_id": id,
                    "content": text,
                    "is_error": is_error
                });
                push_anthropic_message(&mut out, "user", vec![block]);
            }
            _ => {}
        }
    }
    (system_parts.join("\n\n"), out)
}

/// Convierte definiciones OpenAI (`tools[].function`) al esquema Anthropic
/// (`name`, `description`, `input_schema`).
pub fn anthropic_tools_from_openai(tools: &[Value]) -> Vec<Value> {
    tools
        .iter()
        .filter_map(|tool| {
            if tool.get("input_schema").is_some() {
                return Some(tool.clone());
            }
            let function = tool.get("function").unwrap_or(tool);
            let name = function.get("name").and_then(|v| v.as_str())?.trim();
            if name.is_empty() {
                return None;
            }
            let description = function
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let input_schema = function
                .get("parameters")
                .cloned()
                .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
            Some(json!({
                "name": name,
                "description": description,
                "input_schema": input_schema
            }))
        })
        .collect()
}

/// Añade los puntos de caché de prompt de Anthropic (`cache_control:
/// ephemeral`): bloque `system`, última herramienta y último bloque del último
/// mensaje. Debe aplicarse sobre un `Value` de petición recién construido.
fn apply_anthropic_prompt_cache(body: &mut Value) {
    const CACHE_CONTROL: &str = "cache_control";

    // 1) System como array de bloques de texto (Anthropic acepta string o array).
    let system_text = match body.get("system") {
        Some(Value::String(text)) if !text.trim().is_empty() => Some(text.clone()),
        _ => None,
    };
    if let Some(text) = system_text {
        body["system"] = json!([{
            "type": "text",
            "text": text,
            "cache_control": {"type": "ephemeral"}
        }]);
    } else if let Some(blocks) = body.get_mut("system").and_then(Value::as_array_mut) {
        if let Some(last) = blocks.last_mut().and_then(Value::as_object_mut) {
            last.insert(CACHE_CONTROL.to_string(), json!({"type": "ephemeral"}));
        }
    }

    // 2) Tools: el breakpoint va solo en la última definición enviada.
    if let Some(tools) = body.get_mut("tools").and_then(Value::as_array_mut) {
        for tool in tools.iter_mut() {
            if let Some(obj) = tool.as_object_mut() {
                obj.remove(CACHE_CONTROL);
            }
        }
        if let Some(last) = tools.last_mut().and_then(Value::as_object_mut) {
            last.insert(CACHE_CONTROL.to_string(), json!({"type": "ephemeral"}));
        }
    }

    // 3) Messages: cachear el último bloque cacheable del último mensaje.
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    let Some(last_message) = messages.last_mut().and_then(Value::as_object_mut) else {
        return;
    };
    let content_string = last_message
        .get("content")
        .and_then(Value::as_str)
        .map(str::to_string);
    if let Some(text) = content_string {
        if !text.is_empty() {
            last_message.insert(
                "content".to_string(),
                json!([{
                    "type": "text",
                    "text": text,
                    "cache_control": {"type": "ephemeral"}
                }]),
            );
        }
        return;
    }
    if let Some(blocks) = last_message
        .get_mut("content")
        .and_then(Value::as_array_mut)
    {
        for block in blocks.iter_mut().rev() {
            let Some(obj) = block.as_object_mut() else {
                continue;
            };
            let block_type = obj.get("type").and_then(Value::as_str).unwrap_or("");
            if matches!(
                block_type,
                "text" | "image" | "tool_use" | "tool_result" | "document"
            ) {
                obj.insert(CACHE_CONTROL.to_string(), json!({"type": "ephemeral"}));
                break;
            }
        }
    }
}

#[derive(Debug)]
enum AnthropicBlock {
    Text,
    Thinking,
    ToolUse {
        id: String,
        name: String,
        partial: String,
    },
}

/// Acumulador de eventos SSE de Anthropic Messages: texto, bloques
/// `thinking`, `tool_use` con `input_json_delta` y uso de tokens.
#[derive(Debug, Default)]
pub struct AnthropicStreamAccumulator {
    pub content: String,
    pub reasoning: String,
    blocks: BTreeMap<u64, AnthropicBlock>,
    tool_calls: Vec<ToolCall>,
    /// Tokens de prompt totales: entrada facturable + lectura/escritura de caché.
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Tokens de prompt leídos desde la caché (`cache_read_input_tokens`).
    pub cached_tokens: u64,
    pub stop_reason: Option<String>,
    error: Option<String>,
}

impl AnthropicStreamAccumulator {
    fn finalize_block(&mut self, index: u64) {
        if let Some(AnthropicBlock::ToolUse { id, name, partial }) = self.blocks.remove(&index) {
            if name.trim().is_empty() {
                return;
            }
            let arguments = if partial.trim().is_empty() {
                "{}".to_string()
            } else {
                partial
            };
            let id = if id.trim().is_empty() {
                format!("toolu_{}", self.tool_calls.len() + 1)
            } else {
                id
            };
            self.tool_calls.push(ToolCall {
                id,
                name: name.trim().to_string(),
                arguments,
            });
        }
    }

    /// Procesa una línea SSE (`data: {...}`); ignora `event:` y comentarios.
    pub fn feed_line(&mut self, line: &str) {
        let mut noop = |_: StreamDeltaKind, _: &str| {};
        self.feed_line_streaming(line, &mut noop);
    }

    /// Procesa una línea SSE y notifica en vivo texto y razonamiento.
    pub fn feed_line_streaming(
        &mut self,
        line: &str,
        on_delta: &mut dyn FnMut(StreamDeltaKind, &str),
    ) {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix("data:") else {
            return;
        };
        let data = rest.trim();
        if data.is_empty() || data == "[DONE]" {
            return;
        }
        if let Ok(value) = serde_json::from_str::<Value>(data) {
            self.feed_value_with(&value, on_delta);
        }
    }

    /// Procesa un evento JSON ya deserializado.
    pub fn feed_value(&mut self, value: &Value) {
        let mut noop = |_: StreamDeltaKind, _: &str| {};
        self.feed_value_with(value, &mut noop);
    }

    /// Procesa un evento JSON ya deserializado y notifica sus deltas.
    pub fn feed_value_streaming(
        &mut self,
        value: &Value,
        on_delta: &mut dyn FnMut(StreamDeltaKind, &str),
    ) {
        self.feed_value_with(value, on_delta);
    }

    fn feed_value_with(&mut self, value: &Value, on_delta: &mut dyn FnMut(StreamDeltaKind, &str)) {
        let kind = value.get("type").and_then(|v| v.as_str()).unwrap_or("");
        match kind {
            "error" => {
                let message = value
                    .pointer("/error/message")
                    .and_then(|v| v.as_str())
                    .or_else(|| value.pointer("/error/type").and_then(|v| v.as_str()))
                    .unwrap_or("error de Anthropic");
                self.error = Some(message.to_string());
            }
            "message_start" => {
                if let Some(usage) = value.pointer("/message/usage") {
                    let input = usage
                        .get("input_tokens")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                    let cache_read = usage
                        .get("cache_read_input_tokens")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                    let cache_creation = usage
                        .get("cache_creation_input_tokens")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                    if usage.get("input_tokens").is_some() || cache_read > 0 || cache_creation > 0 {
                        // Anthropic informa `input_tokens` sin la caché; se
                        // normaliza al prompt total para calcular el acierto.
                        self.input_tokens = input + cache_read + cache_creation;
                        self.cached_tokens = cache_read;
                    }
                    if let Some(output) = usage.get("output_tokens").and_then(|v| v.as_u64()) {
                        self.output_tokens = output;
                    }
                }
            }
            "content_block_start" => {
                let index = value.get("index").and_then(|v| v.as_u64()).unwrap_or(0);
                let Some(block) = value.get("content_block") else {
                    return;
                };
                match block.get("type").and_then(|v| v.as_str()).unwrap_or("") {
                    "text" => {
                        self.blocks.insert(index, AnthropicBlock::Text);
                        let text = content_to_text(block.get("text"));
                        if !text.is_empty() {
                            self.content.push_str(&text);
                            on_delta(StreamDeltaKind::Text, &text);
                        }
                    }
                    "thinking" => {
                        self.blocks.insert(index, AnthropicBlock::Thinking);
                        let text = content_to_text(block.get("thinking"));
                        if !text.is_empty() {
                            self.reasoning.push_str(&text);
                            on_delta(StreamDeltaKind::Reasoning, &text);
                        }
                    }
                    "tool_use" => {
                        let id = block
                            .get("id")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let name = block
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let partial = block
                            .get("input")
                            .filter(|input| {
                                input
                                    .as_object()
                                    .map(|map| !map.is_empty())
                                    .unwrap_or(false)
                            })
                            .and_then(|input| serde_json::to_string(input).ok())
                            .unwrap_or_default();
                        self.blocks
                            .insert(index, AnthropicBlock::ToolUse { id, name, partial });
                    }
                    _ => {}
                }
            }
            "content_block_delta" => {
                let index = value.get("index").and_then(|v| v.as_u64()).unwrap_or(0);
                let Some(delta) = value.get("delta") else {
                    return;
                };
                match delta.get("type").and_then(|v| v.as_str()).unwrap_or("") {
                    "text_delta" => {
                        if let Some(text) = delta.get("text").and_then(|v| v.as_str()) {
                            self.content.push_str(text);
                            if !text.is_empty() {
                                on_delta(StreamDeltaKind::Text, text);
                            }
                        }
                    }
                    "thinking_delta" => {
                        if let Some(text) = delta.get("thinking").and_then(|v| v.as_str()) {
                            self.reasoning.push_str(text);
                            if !text.is_empty() {
                                on_delta(StreamDeltaKind::Reasoning, text);
                            }
                        }
                    }
                    "input_json_delta" => {
                        if let Some(chunk) = delta.get("partial_json").and_then(|v| v.as_str()) {
                            if let Some(AnthropicBlock::ToolUse { partial, .. }) =
                                self.blocks.get_mut(&index)
                            {
                                partial.push_str(chunk);
                            }
                        }
                    }
                    _ => {}
                }
            }
            "content_block_stop" => {
                let index = value.get("index").and_then(|v| v.as_u64()).unwrap_or(0);
                self.finalize_block(index);
            }
            "message_delta" => {
                if let Some(output) = value
                    .pointer("/usage/output_tokens")
                    .and_then(|v| v.as_u64())
                {
                    self.output_tokens = output;
                }
                if let Some(stop) = value.pointer("/delta/stop_reason").and_then(|v| v.as_str()) {
                    self.stop_reason = Some(stop.to_string());
                }
            }
            _ => {}
        }
    }

    /// Cierra bloques pendientes y devuelve la respuesta normalizada.
    pub fn finish(mut self) -> Result<ChatReply, LlmError> {
        let pending: Vec<u64> = self.blocks.keys().copied().collect();
        for index in pending {
            self.finalize_block(index);
        }
        if let Some(error) = self.error {
            return Err(LlmError::InvalidResponse(error));
        }
        Ok(ChatReply {
            content: self.content,
            reasoning: self.reasoning,
            tool_calls: self.tool_calls,
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            cached_tokens: self.cached_tokens,
        })
    }
}

/// Chat Anthropic Messages API con streaming SSE y herramientas
/// (`tool_use` / `tool_result`). El historial se recibe en formato OpenAI y se
/// convierte antes de enviarlo; la respuesta SSE se acumula en un `ChatReply`.
pub fn anthropic_chat_with_tools(
    provider: &AnthropicProvider,
    messages: &[Value],
    tools: &[Value],
) -> Result<ChatReply, LlmError> {
    let mut noop = |_: StreamDeltaKind, _: &str| {};
    anthropic_chat_with_tools_stream(provider, messages, tools, &mut noop)
}

/// Chat Anthropic con streaming SSE real: emite bloques `thinking` y
/// `text` en vivo a través de `on_delta` mientras se acumula la respuesta.
pub fn anthropic_chat_with_tools_stream(
    provider: &AnthropicProvider,
    messages: &[Value],
    tools: &[Value],
    on_delta: &mut dyn FnMut(StreamDeltaKind, &str),
) -> Result<ChatReply, LlmError> {
    anthropic_chat_with_tools_stream_retry(
        provider,
        messages,
        tools,
        on_delta,
        RetryPolicy::from_env(),
    )
}

/// Como `anthropic_chat_with_tools_stream`, con política de reintentos explícita.
pub fn anthropic_chat_with_tools_stream_retry(
    provider: &AnthropicProvider,
    messages: &[Value],
    tools: &[Value],
    on_delta: &mut dyn FnMut(StreamDeltaKind, &str),
    policy: RetryPolicy,
) -> Result<ChatReply, LlmError> {
    let url = format!("{}/v1/messages", provider.base_url);
    let (system, converted_messages) = anthropic_messages_from_openai(messages);
    let anthropic_tools = anthropic_tools_from_openai(tools);
    let mut use_reasoning = provider.thinking != ThinkingEffort::Off
        && !models_cache::is_reasoning_unsupported("anthropic", &provider.model);
    for attempt in 0..2 {
        let mut body = json!({
            "model": provider.model,
            "max_tokens": 8192,
            "stream": true,
            "messages": converted_messages
        });
        if !system.trim().is_empty() {
            body["system"] = Value::String(system.clone());
        }
        if !anthropic_tools.is_empty() {
            body["tools"] = Value::Array(anthropic_tools.clone());
        }
        apply_anthropic_prompt_cache(&mut body);
        if use_reasoning {
            apply_anthropic_thinking(&mut body, "anthropic", &provider.model, provider.thinking);
        }
        let response = send_with_retry(policy, || {
            provider
                .agent
                .post(&url)
                .header("x-api-key", &provider.api_key)
                .header("anthropic-version", "2023-06-01")
                .json(&body)
                .send()
        })?;
        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().unwrap_or_default();
            if attempt == 0 && use_reasoning && is_reasoning_rejection(status.as_u16(), &text) {
                models_cache::mark_reasoning_unsupported("anthropic", &provider.model);
                use_reasoning = false;
                continue;
            }
            return Err(LlmError::InvalidResponse(format!(
                "HTTP {status}: {}",
                text.chars().take(300).collect::<String>()
            )));
        }
        let mut accumulator = AnthropicStreamAccumulator::default();
        let reader = std::io::BufReader::new(response);
        for line in reader.lines() {
            let line = line.map_err(|e| LlmError::Network(e.to_string()))?;
            accumulator.feed_line_streaming(&line, on_delta);
        }
        let reply = accumulator.finish()?;
        if reply.content.is_empty() && reply.reasoning.is_empty() && reply.tool_calls.is_empty() {
            return Err(LlmError::InvalidResponse(
                "respuesta SSE vacía de Anthropic".to_string(),
            ));
        }
        return Ok(reply);
    }
    Err(LlmError::InvalidResponse(
        "Anthropic rechazó la petición incluso sin razonamiento".to_string(),
    ))
}

/// Selector de proveedor con herramientas según el entorno
/// (`KITSUNE_PROVIDER` = `anthropic` | `openai` | `nvidia`).
pub enum AgentProvider {
    OpenAi(OpenAiProvider),
    Anthropic(AnthropicProvider),
}

impl AgentProvider {
    pub fn from_env() -> Option<Self> {
        let paths = Paths::from_env();
        let store = ProvidersStore::load(&paths);
        let cache = ModelsCache::load(&paths);
        let active = providers::normalize_provider_id(&store.active_provider);
        if store.active_provider != "local" && store.is_configured(active) {
            let model = if store.active_model.trim().is_empty() {
                None
            } else {
                Some(store.active_model.as_str())
            };
            let model_for_thinking = model
                .map(str::to_string)
                .unwrap_or_else(|| store.effective_model(active));
            let effort = cache.effective_thinking(active, &model_for_thinking, store.thinking);
            if active == "anthropic" {
                if let Some(provider) = anthropic_from_store(&store, model, effort) {
                    return Some(Self::Anthropic(provider));
                }
            } else if let Some(provider) = openai_from_store(&store, active, model, effort) {
                return Some(Self::OpenAi(provider));
            }
        }
        let preference = env_nonempty("KITSUNE_PROVIDER").map(|value| value.to_ascii_lowercase());
        match preference.as_deref() {
            Some("anthropic") | Some("claude") => {
                AnthropicProvider::from_env().map(Self::Anthropic)
            }
            Some("openai") | Some("openai-compatible") | Some("nvidia") | Some("nim") => {
                OpenAiProvider::from_env().map(Self::OpenAi)
            }
            Some("kilo") | Some("kilo-gateway") | Some("kilocode") => {
                openai_provider_for("kilo", None).map(Self::OpenAi)
            }
            Some("opencode") | Some("opencode-zen") | Some("zen") => {
                openai_provider_for("opencode", None).map(Self::OpenAi)
            }
            Some("opencode-go") | Some("opencode_go") => {
                openai_provider_for("opencode-go", None).map(Self::OpenAi)
            }
            _ => OpenAiProvider::from_env()
                .map(Self::OpenAi)
                .or_else(|| AnthropicProvider::from_env().map(Self::Anthropic)),
        }
    }

    pub fn name(&self) -> &str {
        match self {
            Self::OpenAi(provider) => ToolChatProvider::name(provider),
            Self::Anthropic(_) => "anthropic",
        }
    }

    pub fn model(&self) -> &str {
        match self {
            Self::OpenAi(provider) => ToolChatProvider::model(provider),
            Self::Anthropic(provider) => &provider.model,
        }
    }
}

impl ToolChatProvider for AgentProvider {
    fn name(&self) -> &str {
        AgentProvider::name(self)
    }

    fn model(&self) -> &str {
        AgentProvider::model(self)
    }

    fn chat_with_tools(&self, messages: &[Value], tools: &[Value]) -> Result<ChatReply, LlmError> {
        match self {
            Self::OpenAi(provider) => openai_chat_with_tools(provider, messages, tools),
            Self::Anthropic(provider) => anthropic_chat_with_tools(provider, messages, tools),
        }
    }

    fn chat_with_tools_stream(
        &self,
        messages: &[Value],
        tools: &[Value],
        on_delta: &mut dyn FnMut(StreamDeltaKind, &str),
    ) -> Result<ChatReply, LlmError> {
        match self {
            Self::OpenAi(provider) => {
                openai_chat_with_tools_stream(provider, messages, tools, on_delta)
            }
            Self::Anthropic(provider) => {
                anthropic_chat_with_tools_stream(provider, messages, tools, on_delta)
            }
        }
    }
}

fn openai_from_store(
    store: &ProvidersStore,
    provider: &str,
    model_override: Option<&str>,
    thinking: ThinkingEffort,
) -> Option<OpenAiProvider> {
    let id = providers::normalize_provider_id(provider);
    let api_key = store.effective_api_key(id);
    let base = store.effective_base_url(id);
    if id != "custom" && api_key.trim().is_empty() {
        return None;
    }
    if base.trim().is_empty() {
        return None;
    }
    let model = model_override
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| store.effective_model(id));
    Some(
        OpenAiProvider::new(base, api_key, model)
            .with_name(id)
            .with_thinking(thinking),
    )
}

/// Proveedor OpenAI-compatible seleccionable por nombre (`openai`, `nvidia`,
/// `kilo`, `custom`) con un modelo opcional que sustituye al configurado.
pub fn openai_provider_for(provider: &str, model_override: Option<&str>) -> Option<OpenAiProvider> {
    let paths = Paths::from_env();
    let store = ProvidersStore::load(&paths);
    let cache = ModelsCache::load(&paths);
    let id = providers::normalize_provider_id(provider);
    let model = model_override
        .map(str::to_string)
        .unwrap_or_else(|| store.effective_model(id));
    let effort = cache.effective_thinking(id, &model, store.thinking);
    openai_from_store(&store, provider, model_override, effort)
}

/// Construye el proveedor seleccionado desde el store persistente (o eco local).
/// Permite cambiar de proveedor/modelo/razonamiento en caliente sin reiniciar.
pub fn provider_from_store(
    store: &ProvidersStore,
    provider: &str,
    model_override: Option<&str>,
    thinking: ThinkingEffort,
) -> Option<std::sync::Arc<dyn ToolChatProvider>> {
    let key = provider.trim().to_ascii_lowercase();
    if key == "local" || key == "echo" {
        return Some(std::sync::Arc::new(EchoProvider::new("echo")));
    }
    let id = providers::normalize_provider_id(&key);
    if id == "anthropic" {
        return anthropic_from_store(store, model_override, thinking)
            .map(|provider| std::sync::Arc::new(provider) as std::sync::Arc<dyn ToolChatProvider>);
    }
    openai_from_store(store, id, model_override, thinking)
        .map(|provider| std::sync::Arc::new(provider) as std::sync::Arc<dyn ToolChatProvider>)
}

/// Lista universal y dinámica de modelos seleccionables: todos los modelos
/// cacheados de `/models` + models.dev, el modelo activo/manual y el eco local.
pub fn selectable_models_from(store: &ProvidersStore, cache: &ModelsCache) -> Vec<ModelChoice> {
    let mut choices = Vec::new();
    for id in providers::PROVIDER_IDS {
        if !store.is_configured(id) {
            continue;
        }
        let mut models = cache.model_ids_for(id);
        let active_model = if store.active_provider == *id {
            store.active_model.trim().to_string()
        } else {
            String::new()
        };
        if !active_model.is_empty() && !models.iter().any(|item| item == &active_model) {
            models.insert(0, active_model);
        }
        if models.is_empty() {
            let effective = store.effective_model(id);
            if !effective.trim().is_empty() {
                models.push(effective);
            }
        }
        for model in models {
            if model.trim().is_empty() {
                continue;
            }
            choices.push(ModelChoice {
                provider: (*id).to_string(),
                model,
                configured: true,
            });
        }
    }
    choices.push(ModelChoice {
        provider: "local".to_string(),
        model: "echo".to_string(),
        configured: true,
    });
    choices
}

/// Modelo seleccionable para la GUI/CLI (proveedor + modelo + si hay clave).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelChoice {
    pub provider: String,
    pub model: String,
    pub configured: bool,
}

/// Estado visible de un proveedor (sin exponer nunca la clave).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderStatus {
    pub name: String,
    pub configured: bool,
    pub model: String,
    pub detail: String,
}

/// Estado de proveedores a partir de un store persistente.
pub fn provider_statuses_from_store(store: &ProvidersStore) -> Vec<ProviderStatus> {
    let mut statuses: Vec<ProviderStatus> = providers::provider_defaults()
        .into_iter()
        .map(|defaults| ProviderStatus {
            name: defaults.name.to_string(),
            configured: store.is_configured(defaults.id),
            model: store.effective_model(defaults.id),
            detail: format!(
                "{} · {} · providers.json + entorno · bucle de herramientas",
                defaults.key_env, defaults.base_env
            ),
        })
        .collect();
    statuses.push(ProviderStatus {
        name: "Local (eco)".to_string(),
        configured: true,
        model: "echo".to_string(),
        detail: "siempre disponible, sin red ni claves".to_string(),
    });
    statuses.shrink_to_fit();
    statuses
}

/// Precio por millón de tokens de un modelo (USD).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TokenPricing {
    pub input_per_million: f64,
    pub output_per_million: f64,
}

/// Tarifa orientativa por modelo. Los modelos desconocidos cuestan 0 USD
/// (se pueden fijar tarifas con `KITSUNE_PRICE_INPUT`/`KITSUNE_PRICE_OUTPUT`).
pub fn pricing_for(model: &str) -> TokenPricing {
    let m = model.to_ascii_lowercase();
    let table: &[(&str, f64, f64)] = &[
        ("gpt-4o-mini", 0.15, 0.60),
        ("gpt-4o", 2.50, 10.0),
        ("gpt-4.1-nano", 0.10, 0.40),
        ("gpt-4.1-mini", 0.40, 1.60),
        ("gpt-4.1", 2.00, 8.00),
        ("o4-mini", 1.10, 4.40),
        ("o3-mini", 1.10, 4.40),
        ("o3", 2.00, 8.00),
        ("gpt-4-turbo", 10.0, 30.0),
        ("gpt-3.5-turbo", 0.50, 1.50),
        ("claude-opus-4", 15.0, 75.0),
        ("claude-sonnet-4", 3.0, 15.0),
        ("claude-3-7-sonnet", 3.0, 15.0),
        ("claude-3-5-sonnet", 3.0, 15.0),
        ("claude-3-5-haiku", 0.80, 4.0),
        ("claude-3-haiku", 0.25, 1.25),
        ("claude-3-opus", 15.0, 75.0),
    ];
    for (needle, input, output) in table {
        if m.contains(needle) {
            return TokenPricing {
                input_per_million: *input,
                output_per_million: *output,
            };
        }
    }
    TokenPricing {
        input_per_million: 0.0,
        output_per_million: 0.0,
    }
}

/// Tarifa efectiva: la del modelo con posibles overrides de entorno
/// (`KITSUNE_PRICE_INPUT` / `KITSUNE_PRICE_OUTPUT`, USD por millón).
pub fn pricing_from_env(model: &str) -> TokenPricing {
    let base = pricing_for(model);
    let parse = |key: &str| -> Option<f64> {
        std::env::var(key)
            .ok()
            .and_then(|value| value.trim().parse::<f64>().ok())
            .filter(|value| value.is_finite() && *value >= 0.0)
    };
    TokenPricing {
        input_per_million: parse("KITSUNE_PRICE_INPUT").unwrap_or(base.input_per_million),
        output_per_million: parse("KITSUNE_PRICE_OUTPUT").unwrap_or(base.output_per_million),
    }
}

/// Coste en USD con tarifa explícita (sin leer el entorno; testeable).
pub fn cost_with(
    model: &str,
    input_tokens: u64,
    output_tokens: u64,
    pricing: Option<TokenPricing>,
) -> f64 {
    let p = pricing.unwrap_or_else(|| pricing_for(model));
    (input_tokens as f64 / 1_000_000.0) * p.input_per_million
        + (output_tokens as f64 / 1_000_000.0) * p.output_per_million
}

/// Coste estimado en USD de una llamada (tarifas del modelo u overrides).
pub fn estimate_cost(model: &str, input_tokens: u64, output_tokens: u64) -> f64 {
    cost_with(
        model,
        input_tokens,
        output_tokens,
        Some(pricing_from_env(model)),
    )
}

/// Elige proveedor real si hay credenciales; si no, eco local.
pub fn from_env() -> Box<dyn Provider> {
    if let Some(provider) = AnthropicProvider::from_env() {
        return Box::new(provider);
    }
    if let Some(provider) = OpenAiProvider::from_env() {
        return Box::new(provider);
    }
    Box::new(EchoProvider::default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    fn mock_http_once(
        content_type: &str,
        body: String,
    ) -> (String, Arc<Mutex<String>>, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = Arc::new(Mutex::new(String::new()));
        let captured_clone = captured.clone();
        let content_type = content_type.to_string();
        let handle = std::thread::spawn(move || {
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
                    let headers = String::from_utf8_lossy(&raw[..header_end]).to_ascii_lowercase();
                    let length = headers
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length:"))
                        .and_then(|value| value.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    if raw.len() >= header_end + length {
                        let request = String::from_utf8_lossy(&raw).to_string();
                        *captured_clone.lock().unwrap() = request;
                        break;
                    }
                }
            }
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(reply.as_bytes());
            let _ = stream.flush();
        });
        (format!("http://{addr}"), captured, handle)
    }

    fn sse_lines(events: &[&str]) -> String {
        events
            .iter()
            .map(|payload| format!("data: {payload}\n\n"))
            .collect()
    }

    #[test]
    fn anthropic_stream_acumula_texto_razonamiento_y_tool_use() {
        let mut acc = AnthropicStreamAccumulator::default();
        let lines = [
            "event: message_start",
            "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":15,\"output_tokens\":1}}}",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"pienso \"}}",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"paso a paso\"}}",
            "data: {\"type\":\"content_block_stop\",\"index\":0}",
            "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}",
            "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"Voy a \"}}",
            "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"leerlo\"}}",
            "data: {\"type\":\"content_block_stop\",\"index\":1}",
            "data: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"read\",\"input\":{}}}",
            "data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"pa\"}}",
            "data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"th\\\":\\\"a.txt\\\"}\"}}",
            "data: {\"type\":\"content_block_stop\",\"index\":2}",
            "data: {\"type\":\"content_block_start\",\"index\":3,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_2\",\"name\":\"list_dir\",\"input\":{}}}",
            "data: {\"type\":\"content_block_stop\",\"index\":3}",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":20}}",
            "data: {\"type\":\"message_stop\"}",
        ];
        for line in lines {
            acc.feed_line(line);
        }
        let reply = acc.finish().unwrap();
        assert_eq!(reply.content, "Voy a leerlo");
        assert_eq!(reply.reasoning, "pienso paso a paso");
        assert_eq!(reply.tool_calls.len(), 2);
        assert_eq!(reply.tool_calls[0].id, "toolu_1");
        assert_eq!(reply.tool_calls[0].name, "read");
        assert_eq!(reply.tool_calls[0].arguments, "{\"path\":\"a.txt\"}");
        assert_eq!(reply.tool_calls[1].id, "toolu_2");
        assert_eq!(reply.tool_calls[1].name, "list_dir");
        assert_eq!(reply.tool_calls[1].arguments, "{}");
        assert_eq!(reply.input_tokens, 15);
        assert_eq!(reply.output_tokens, 20);
    }

    #[test]
    fn anthropic_error_sse_se_propaga() {
        let mut acc = AnthropicStreamAccumulator::default();
        acc.feed_line(
            "data: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}",
        );
        let err = acc.finish().unwrap_err();
        assert!(err.to_string().contains("Overloaded"));
    }

    #[test]
    fn anthropic_convierte_historial_tool_use_y_tool_result() {
        let history = vec![
            json!({"role": "system", "content": "Eres Kitsune"}),
            json!({"role": "user", "content": "Lista el directorio"}),
            json!({
                "role": "assistant",
                "content": "Voy a listar",
                "tool_calls": [
                    {"id": "toolu_a", "type": "function", "function": {"name": "list_dir", "arguments": "{\"path\":\".\"}"}},
                    {"id": "toolu_b", "type": "function", "function": {"name": "read", "arguments": {"path": "a.txt"}}}
                ]
            }),
            json!({"role": "tool", "tool_call_id": "toolu_a", "content": "a.txt\nb.txt"}),
            json!({"role": "tool", "tool_call_id": "toolu_b", "content": "ERROR: no existe"}),
            json!({"role": "assistant", "content": "Listo"}),
        ];
        let (system, messages) = anthropic_messages_from_openai(&history);
        assert_eq!(system, "Eres Kitsune");
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[1]["role"], "assistant");
        let assistant_blocks = messages[1]["content"].as_array().unwrap();
        assert_eq!(assistant_blocks[0]["type"], "text");
        assert_eq!(assistant_blocks[1]["type"], "tool_use");
        assert_eq!(assistant_blocks[1]["id"], "toolu_a");
        assert_eq!(assistant_blocks[1]["input"]["path"], ".");
        assert_eq!(assistant_blocks[2]["type"], "tool_use");
        assert_eq!(assistant_blocks[2]["input"]["path"], "a.txt");
        assert_eq!(messages[2]["role"], "user");
        let tool_results = messages[2]["content"].as_array().unwrap();
        assert_eq!(tool_results.len(), 2);
        assert_eq!(tool_results[0]["type"], "tool_result");
        assert_eq!(tool_results[0]["tool_use_id"], "toolu_a");
        assert_eq!(tool_results[0]["is_error"], false);
        assert_eq!(tool_results[1]["tool_use_id"], "toolu_b");
        assert_eq!(tool_results[1]["is_error"], true);
        assert_eq!(messages[3]["role"], "assistant");
        assert_eq!(messages[3]["content"][0]["text"], "Listo");

        let tools = vec![json!({
            "type": "function",
            "function": {
                "name": "list_dir",
                "description": "Lista un directorio",
                "parameters": {"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}
            }
        })];
        let converted = anthropic_tools_from_openai(&tools);
        assert_eq!(converted.len(), 1);
        assert_eq!(converted[0]["name"], "list_dir");
        assert_eq!(converted[0]["input_schema"]["required"][0], "path");
        assert!(converted[0].get("input_schema").is_some());
    }

    #[test]
    fn anthropic_prompt_cache_marca_system_tools_y_ultimo_mensaje() {
        let mut body = json!({
            "model": "claude-sonnet-4",
            "system": "Sistema",
            "tools": [
                {"name": "a", "input_schema": {"type": "object"}},
                {"name": "b", "input_schema": {"type": "object"}}
            ],
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "hola"}]},
                {"role": "assistant", "content": "respuesta"}
            ]
        });
        apply_anthropic_prompt_cache(&mut body);
        assert_eq!(body["system"][0]["type"], json!("text"));
        assert_eq!(body["system"][0]["text"], json!("Sistema"));
        assert_eq!(
            body["system"][0]["cache_control"]["type"],
            json!("ephemeral")
        );
        assert!(body["tools"][0].get("cache_control").is_none());
        assert_eq!(
            body["tools"][1]["cache_control"]["type"],
            json!("ephemeral")
        );
        assert_eq!(body["messages"][1]["content"][0]["type"], json!("text"));
        assert_eq!(
            body["messages"][1]["content"][0]["text"],
            json!("respuesta")
        );
        assert_eq!(
            body["messages"][1]["content"][0]["cache_control"]["type"],
            json!("ephemeral")
        );
    }

    #[test]
    fn anthropic_chat_with_tools_sse_end_to_end() {
        let body = sse_lines(&[
            "{\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":30,\"output_tokens\":0}}}",
            "{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}",
            "{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Ejecuto \"}}",
            "{\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_9\",\"name\":\"list_dir\",\"input\":{}}}",
            "{\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\\\".\\\"}\"}}",
            "{\"type\":\"content_block_stop\",\"index\":1}",
            "{\"type\":\"content_block_stop\",\"index\":0}",
            "{\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":12}}",
            "{\"type\":\"message_stop\"}",
        ]);
        let (base_url, captured, handle) = mock_http_once("text/event-stream", body);
        let provider = AnthropicProvider::new(base_url, "sk-ant-test", "claude-sonnet-4-20250514");
        let messages = vec![
            json!({"role": "system", "content": "Sistema de prueba"}),
            json!({"role": "user", "content": "Lista"}),
            json!({"role": "assistant", "content": "", "tool_calls": [{"id": "toolu_prev", "type": "function", "function": {"name": "read", "arguments": "{\"path\":\"x.txt\"}"}}]}),
            json!({"role": "tool", "tool_call_id": "toolu_prev", "content": "contenido"}),
        ];
        let tools = vec![json!({
            "type": "function",
            "function": {
                "name": "list_dir",
                "description": "Lista",
                "parameters": {"type": "object", "properties": {"path": {"type": "string"}}}
            }
        })];
        let reply = anthropic_chat_with_tools(&provider, &messages, &tools).unwrap();
        handle.join().unwrap();
        let request = captured.lock().unwrap().clone();
        assert!(
            request.contains("x-api-key: sk-ant-test"),
            "request: {request}"
        );
        assert!(request.contains("anthropic-version: 2023-06-01"));
        assert!(request.contains("\"input_schema\""));
        assert!(request.contains("\"tool_result\""));
        assert!(request.contains("\"tool_use_id\":\"toolu_prev\""));
        assert!(request.contains("\"type\":\"tool_use\""));
        let body: Value = serde_json::from_str(
            request
                .split_once("\r\n\r\n")
                .map(|(_, body)| body)
                .unwrap_or(request.as_str()),
        )
        .expect("cuerpo JSON de la petición Anthropic");
        assert_eq!(body["system"][0]["type"], json!("text"));
        assert_eq!(body["system"][0]["text"], json!("Sistema de prueba"));
        assert_eq!(
            body["system"][0]["cache_control"]["type"],
            json!("ephemeral")
        );
        let sent_tools = body["tools"].as_array().expect("tools enviadas");
        assert_eq!(
            sent_tools.last().unwrap()["cache_control"]["type"],
            json!("ephemeral")
        );
        let sent_messages = body["messages"].as_array().expect("mensajes enviados");
        let last_blocks = sent_messages.last().unwrap()["content"]
            .as_array()
            .expect("bloques del último mensaje");
        assert_eq!(
            last_blocks.last().unwrap()["cache_control"]["type"],
            json!("ephemeral")
        );
        assert_eq!(reply.content, "Ejecuto ");
        assert_eq!(reply.tool_calls.len(), 1);
        assert_eq!(reply.tool_calls[0].id, "toolu_9");
        assert_eq!(reply.tool_calls[0].name, "list_dir");
        assert_eq!(reply.tool_calls[0].arguments, "{\"path\":\".\"}");
        assert_eq!(reply.input_tokens, 30);
        assert_eq!(reply.output_tokens, 12);
    }

    #[test]
    fn nim_parsea_content_array_argumentos_objeto_y_function_call_legado() {
        let value = json!({
            "choices": [{
                "message": {
                    "content": [{"type": "text", "text": "Voy "}, {"type": "text", "text": "a listar"}],
                    "reasoning_content": "razono",
                    "tool_calls": [{
                        "id": "",
                        "type": "function",
                        "function": {"name": "list_dir", "arguments": {"path": "."}}
                    }]
                }
            }],
            "usage": {"prompt_tokens": 5, "completion_tokens": 3}
        });
        let reply = parse_openai_chat_response(&value).unwrap();
        assert_eq!(reply.content, "Voy a listar");
        assert_eq!(reply.reasoning, "razono");
        assert_eq!(reply.tool_calls.len(), 1);
        assert_eq!(reply.tool_calls[0].id, "call_auto_1");
        assert_eq!(reply.tool_calls[0].name, "list_dir");
        assert_eq!(reply.tool_calls[0].arguments, "{\"path\":\".\"}");

        let legacy = json!({
            "choices": [{"message": {
                "content": "",
                "function_call": {"name": "read", "arguments": "{\"path\":\"a.txt\"}"}
            }}]
        });
        let reply = parse_openai_chat_response(&legacy).unwrap();
        assert_eq!(reply.tool_calls.len(), 1);
        assert_eq!(reply.tool_calls[0].name, "read");
    }

    #[test]
    fn nim_stream_sse_acumula_tool_calls_incrementales() {
        let body = sse_lines(&[
            "{\"choices\":[{\"delta\":{\"reasoning_content\":\"pienso \"}}]}",
            "{\"choices\":[{\"delta\":{\"content\":\"Voy \"}}]}",
            "{\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_x\",\"function\":{\"name\":\"list_dir\",\"arguments\":\"{\\\"pa\"}}]}}]}",
            "{\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"th\\\":\\\".\\\"}\"}}]}}]}",
            "{\"choices\":[],\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":7}}",
        ]) + "data: [DONE]\n\n";
        let reply = parse_openai_stream(&body).unwrap();
        assert_eq!(reply.content, "Voy ");
        assert_eq!(reply.reasoning, "pienso ");
        assert_eq!(reply.tool_calls.len(), 1);
        assert_eq!(reply.tool_calls[0].id, "call_x");
        assert_eq!(reply.tool_calls[0].name, "list_dir");
        assert_eq!(reply.tool_calls[0].arguments, "{\"path\":\".\"}");
        assert_eq!(reply.input_tokens, 11);
        assert_eq!(reply.output_tokens, 7);
    }

    #[test]
    fn nim_recupera_tool_call_de_content_y_respuesta_sse() {
        let available = vec!["list_dir".to_string(), "read".to_string()];
        let (rest, calls) = extract_tool_calls_from_content(
            "Voy a mirar.\n<tool_call>{\"name\":\"list_dir\",\"arguments\":{\"path\":\".\"}}</tool_call>",
            &available,
        )
        .unwrap();
        assert_eq!(rest, "Voy a mirar.");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "list_dir");
        assert_eq!(calls[0].arguments, "{\"path\":\".\"}");
        assert!(extract_tool_calls_from_content("{\"clave\":\"valor\"}", &available).is_none());
        assert_eq!(
            extract_tool_calls_from_content(
                "{\"name\":\"read\",\"arguments\":{\"path\":\"a.txt\"}}",
                &available
            )
            .unwrap()
            .1[0]
                .name,
            "read"
        );

        // Respuesta HTTP 200 con JSON cuyo `content` trae la intención de tool.
        let body = json!({
            "choices": [{"message": {
                "content": "<tool_call>{\"name\":\"list_dir\",\"arguments\":{\"path\":\".\"}}</tool_call>",
                "reasoning_content": "debo listar"
            }}],
            "usage": {"prompt_tokens": 9, "completion_tokens": 4}
        })
        .to_string();
        let (base_url, _captured, handle) = mock_http_once("application/json", body);
        let provider =
            OpenAiProvider::new(base_url, "sk-nim", "nvidia/nemotron-3.5-lightning-30b-a3b");
        let tools = vec![json!({
            "type": "function",
            "function": {"name": "list_dir", "description": "Lista", "parameters": {"type": "object"}}
        })];
        let messages = vec![json!({"role": "user", "content": "lista"})];
        let reply = openai_chat_with_tools(&provider, &messages, &tools).unwrap();
        handle.join().unwrap();
        assert_eq!(reply.content, "");
        assert_eq!(reply.reasoning, "debo listar");
        assert_eq!(reply.tool_calls.len(), 1);
        assert_eq!(reply.tool_calls[0].name, "list_dir");

        // Respuesta SSE inesperada (p. ej. gateway NIM): también se interpreta.
        let sse = sse_lines(&[
            "{\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_s\",\"function\":{\"name\":\"read\",\"arguments\":\"{\\\"path\\\":\\\"README.md\\\"}\"}}]}}]}",
        ]);
        let (base_url, _captured, handle) = mock_http_once("text/event-stream", sse);
        let provider =
            OpenAiProvider::new(base_url, "sk-nim", "nvidia/nemotron-3.5-lightning-30b-a3b");
        let reply = openai_chat_with_tools(&provider, &messages, &tools).unwrap();
        handle.join().unwrap();
        assert_eq!(reply.tool_calls.len(), 1);
        assert_eq!(reply.tool_calls[0].name, "read");
        assert_eq!(reply.tool_calls[0].arguments, "{\"path\":\"README.md\"}");
    }

    #[test]
    fn el_eco_se_trocea_y_recompone() {
        let provider = EchoProvider::default();
        let chunks = provider.stream_turn("hola mundo").unwrap();
        assert!(chunks.len() >= 2);
        assert!(chunks.iter().all(|c| c.chars().count() <= 12));
        assert_eq!(chunks.concat(), "eco: hola mundo");
    }

    #[test]
    fn texto_vacio_no_genera_trozos() {
        assert!(split_chunks("", 10).is_empty());
        assert_eq!(split_chunks("abc", 0), vec!["abc".to_string()]);
    }

    #[test]
    fn parsea_respuesta_con_tool_calls_y_uso() {
        let value = json!({
            "choices": [{
                "message": {
                    "content": "Voy a leerlo",
                    "tool_calls": [{
                        "id": "c1",
                        "type": "function",
                        "function": {"name": "read", "arguments": "{\"path\":\"a.txt\"}"}
                    }]
                }
            }],
            "usage": {"prompt_tokens": 12, "completion_tokens": 7}
        });
        let reply = parse_openai_chat_response(&value).unwrap();
        assert_eq!(reply.content, "Voy a leerlo");
        assert_eq!(reply.tool_calls.len(), 1);
        assert_eq!(reply.tool_calls[0].name, "read");
        assert_eq!(reply.input_tokens, 12);
        assert_eq!(reply.output_tokens, 7);
        assert!(parse_openai_chat_response(&json!({})).is_err());
    }

    #[test]
    fn tarifas_y_coste_estimado() {
        let mini = pricing_for("gpt-4o-mini-2024-07-18");
        assert_eq!(mini.input_per_million, 0.15);
        assert_eq!(mini.output_per_million, 0.60);
        assert!((cost_with("gpt-4o-mini", 1_000_000, 0, None) - 0.15).abs() < 1e-12);
        assert!((cost_with("claude-sonnet-4-20250514", 0, 1_000_000, None) - 15.0).abs() < 1e-12);
        assert_eq!(cost_with("modelo-desconocido", 10_000, 10_000, None), 0.0);
        assert_eq!(
            cost_with(
                "x",
                1_000_000,
                1_000_000,
                Some(TokenPricing {
                    input_per_million: 2.0,
                    output_per_million: 3.0
                })
            ),
            5.0
        );
    }

    #[test]
    fn parsea_razonamiento_en_respuesta_y_sse() {
        let value = json!({
            "choices": [{
                "message": {
                    "content": "respuesta",
                    "reasoning_content": "pienso paso a paso"
                }
            }]
        });
        let reply = parse_openai_chat_response(&value).unwrap();
        assert_eq!(reply.reasoning, "pienso paso a paso");
        assert_eq!(reply.content, "respuesta");
        let line = "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"trozo\"}}]}";
        assert_eq!(parse_openai_reasoning_delta(line).as_deref(), Some("trozo"));
        let alt = "data: {\"choices\":[{\"delta\":{\"reasoning\":\"otro\"}}]}";
        assert_eq!(parse_openai_reasoning_delta(alt).as_deref(), Some("otro"));
        assert!(parse_openai_reasoning_delta("data: [DONE]").is_none());
        let choices = selectable_models_from(&ProvidersStore::default(), &ModelsCache::default());
        assert!(choices
            .iter()
            .any(|c| c.provider == "local" && c.configured));
    }

    #[test]
    fn respeta_utf8() {
        let chunks = split_chunks("añb𝄞c", 2);
        assert_eq!(chunks.concat(), "añb𝄞c");
        assert!(chunks.iter().all(|c| c.chars().count() <= 2));
    }

    #[test]
    fn detecta_rechazo_de_razonamiento_y_adapta_cuerpos() {
        assert!(is_reasoning_rejection(
            400,
            "Unrecognized request argument supplied: reasoning_effort"
        ));
        assert!(is_reasoning_rejection(
            400,
            "thinking is not supported for this model"
        ));
        assert!(!is_reasoning_rejection(401, "invalid api key"));
        assert!(!is_reasoning_rejection(400, "model not found"));
        let mut deepseek = json!({"model": "deepseek-r1"});
        apply_openai_reasoning(
            &mut deepseek,
            "openrouter",
            "deepseek/deepseek-r1",
            ThinkingEffort::High,
        );
        assert_eq!(deepseek["reasoning_effort"], json!("high"));
        assert_eq!(deepseek["thinking"]["type"], json!("enabled"));
        let mut nim = json!({"model": "nvidia/nemotron"});
        apply_openai_reasoning(&mut nim, "nvidia", "nvidia/nemotron", ThinkingEffort::Low);
        assert_eq!(nim["chat_template_kwargs"]["thinking"], json!(true));
        assert_eq!(nim["chat_template_kwargs"]["low_effort"], json!(true));
        let mut anth = json!({"max_tokens": 8192});
        apply_anthropic_thinking(
            &mut anth,
            "anthropic",
            "claude-sonnet-4",
            ThinkingEffort::High,
        );
        assert_eq!(anth["thinking"]["type"], json!("enabled"));
        assert_eq!(anth["thinking"]["budget_tokens"], json!(8192));
        assert!(anth["max_tokens"].as_u64().unwrap() > 8192);
        let mut plain = json!({"model": "gpt-4o"});
        apply_openai_reasoning(&mut plain, "openai", "gpt-4o", ThinkingEffort::Medium);
        assert!(plain.get("reasoning_effort").is_none());
    }

    #[test]
    fn base64_y_vision_openai_a_anthropic() {
        assert_eq!(base64_encode(b"hola"), "aG9sYQ==");
        assert_eq!(base64_encode(b"ab"), "YWI=");
        assert_eq!(base64_encode(b"a"), "YQ==");
        assert_eq!(image_media_type("foto.PNG"), Some("image/png"));
        assert_eq!(image_media_type("nota.txt"), None);
        let messages = vec![json!({
            "role": "user",
            "content": [
                {"type": "text", "text": "¿Qué hay aquí?"},
                {"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,aG9sYQ=="}}
            ]
        })];
        let (system, converted) = anthropic_messages_from_openai(&messages);
        assert!(system.is_empty());
        let blocks = converted[0]["content"].as_array().unwrap();
        assert_eq!(blocks[0]["type"], json!("text"));
        assert_eq!(blocks[1]["type"], json!("image"));
        assert_eq!(blocks[1]["source"]["type"], json!("base64"));
        assert_eq!(blocks[1]["source"]["media_type"], json!("image/jpeg"));
        assert_eq!(blocks[1]["source"]["data"], json!("aG9sYQ=="));
    }

    #[test]
    fn extrae_tokens_de_cache_openai_deepseek_y_anthropic() {
        let openai = json!({
            "choices": [{"message": {"content": "hola"}}],
            "usage": {"prompt_tokens": 1000, "completion_tokens": 10, "prompt_tokens_details": {"cached_tokens": 960}}
        });
        let reply = parse_openai_chat_response(&openai).unwrap();
        assert_eq!(reply.input_tokens, 1000);
        assert_eq!(reply.cached_tokens, 960);
        assert!((cache_hit_percent(reply.cached_tokens, reply.input_tokens) - 96.0).abs() < 1e-9);

        let deepseek = json!({
            "choices": [{"message": {"content": "hola"}}],
            "usage": {"prompt_tokens": 500, "completion_tokens": 5, "prompt_cache_hit_tokens": 375}
        });
        assert_eq!(
            parse_openai_chat_response(&deepseek).unwrap().cached_tokens,
            375
        );

        // Streaming OpenAI: el chunk final de usage trae los tokens cacheados.
        let mut acc = OpenAiStreamAccumulator::default();
        acc.feed_line("data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}")
            .unwrap();
        acc.feed_line(
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":800,\"completion_tokens\":12,\"prompt_tokens_details\":{\"cached_tokens\":780}}}",
        )
        .unwrap();
        let reply = acc.finish();
        assert_eq!(reply.input_tokens, 800);
        assert_eq!(reply.cached_tokens, 780);

        // Anthropic: input_tokens excluye caché; se normaliza al prompt total.
        let mut anth = AnthropicStreamAccumulator::default();
        anth.feed_value(&json!({
            "type": "message_start",
            "message": {"usage": {"input_tokens": 20, "cache_read_input_tokens": 900, "cache_creation_input_tokens": 80, "output_tokens": 1}}
        }));
        anth.feed_value(&json!({
            "type": "content_block_start",
            "index": 0,
            "content_block": {"type": "text", "text": "hola"}
        }));
        let reply = anth.finish().unwrap();
        assert_eq!(reply.input_tokens, 1000);
        assert_eq!(reply.cached_tokens, 900);
        assert!((cache_hit_percent(reply.cached_tokens, reply.input_tokens) - 90.0).abs() < 1e-9);
        assert_eq!(cache_hit_percent(0, 0), 0.0);
    }

    #[test]
    fn politica_de_reintentos_y_estados_transitorios() {
        let policy = RetryPolicy::default();
        assert_eq!(policy.max_retries, 2);
        assert_eq!(policy.base_ms, 500);
        assert!(is_transient_status(429));
        assert!(is_transient_status(500));
        assert!(is_transient_status(503));
        assert!(is_transient_status(408));
        assert!(!is_transient_status(400));
        assert!(!is_transient_status(401));
        assert!(!is_transient_status(404));
        assert_eq!(retry_delay_ms(0, 500, 15_000, None), 500);
        assert_eq!(retry_delay_ms(1, 500, 15_000, None), 1000);
        assert_eq!(retry_delay_ms(2, 500, 15_000, None), 2000);
        assert_eq!(retry_delay_ms(10, 500, 15_000, None), 15_000);
        assert_eq!(retry_delay_ms(0, 500, 15_000, Some(0)), 500);
        assert_eq!(retry_delay_ms(0, 500, 15_000, Some(3)), 3000);
        assert_eq!(retry_delay_ms(0, 500, 15_000, Some(120)), 15_000);
    }

    type MockReply = (u16, Vec<(&'static str, &'static str)>, String);
    type MockSequence = (String, Arc<Mutex<usize>>, std::thread::JoinHandle<()>);

    fn mock_http_sequence(replies: Vec<MockReply>) -> MockSequence {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let counter = Arc::new(Mutex::new(0usize));
        let counter_clone = counter.clone();
        let handle = std::thread::spawn(move || {
            for (status, headers, body) in replies {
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
                            break;
                        }
                    }
                }
                *counter_clone.lock().unwrap() += 1;
                let extra: String = headers
                    .iter()
                    .map(|(key, value)| format!("{key}: {value}\r\n"))
                    .collect();
                let reply = format!(
                    "HTTP/1.1 {status} Status\r\nContent-Type: application/json\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(reply.as_bytes());
                let _ = stream.flush();
            }
        });
        (format!("http://{addr}"), counter, handle)
    }

    #[test]
    fn reintenta_429_con_retry_after_y_luego_responde() {
        let ok_body = json!({
            "choices": [{"message": {"content": "respuesta tras reintento"}}],
            "usage": {"prompt_tokens": 3, "completion_tokens": 2}
        })
        .to_string();
        let (base_url, counter, handle) = mock_http_sequence(vec![
            (
                429,
                vec![("Retry-After", "0")],
                "{\"error\":\"rate limited\"}".to_string(),
            ),
            (200, vec![], ok_body),
        ]);
        let provider = OpenAiProvider::new(base_url, "sk-prueba", "gpt-4o-mini");
        let policy = RetryPolicy {
            max_retries: 2,
            base_ms: 10,
            max_delay_ms: 50,
        };
        let messages = vec![json!({"role": "user", "content": "hola"})];
        let reply = openai_chat_with_tools_retry(&provider, &messages, &[], policy).unwrap();
        assert_eq!(reply.content, "respuesta tras reintento");
        assert_eq!(*counter.lock().unwrap(), 2);
        handle.join().unwrap();
    }

    #[test]
    fn no_reintenta_401_y_agota_5xx_segun_politica() {
        let (base_url, counter, handle) = mock_http_sequence(vec![(
            401,
            vec![],
            "{\"error\":\"invalid api key\"}".to_string(),
        )]);
        let provider = OpenAiProvider::new(base_url, "sk-mala", "gpt-4o-mini");
        let policy = RetryPolicy {
            max_retries: 3,
            base_ms: 10,
            max_delay_ms: 50,
        };
        let messages = vec![json!({"role": "user", "content": "hola"})];
        let error = openai_chat_with_tools_retry(&provider, &messages, &[], policy).unwrap_err();
        assert!(error.to_string().contains("HTTP 401"));
        assert_eq!(*counter.lock().unwrap(), 1);
        handle.join().unwrap();

        let (base_url, counter, handle) = mock_http_sequence(vec![
            (503, vec![], "{\"error\":\"overloaded\"}".to_string()),
            (503, vec![], "{\"error\":\"overloaded\"}".to_string()),
        ]);
        let provider = OpenAiProvider::new(base_url, "sk-prueba", "gpt-4o-mini");
        let policy = RetryPolicy {
            max_retries: 1,
            base_ms: 10,
            max_delay_ms: 50,
        };
        let error = openai_chat_with_tools_retry(&provider, &messages, &[], policy).unwrap_err();
        assert!(error.to_string().contains("HTTP 503"));
        assert_eq!(*counter.lock().unwrap(), 2);
        handle.join().unwrap();
    }
}
