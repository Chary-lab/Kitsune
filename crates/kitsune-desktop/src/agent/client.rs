//! Cliente LLM universal: streaming SSE para APIs OpenAI-compatible (OpenAI,
//! OpenRouter, NVIDIA NIM, endpoints compatibles), Anthropic Messages y un
//! proveedor Mock guionado para el modo de prueba sin API key.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use futures::StreamExt;
use reqwest::header::{
    AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue, RETRY_AFTER,
};
use serde_json::{Value, json};

use crate::agent::context::{AttachmentKind, Message, Role};
use crate::agent::models::{ProviderKind, ResolvedModel, TokenUsage};
use crate::blood::compressor::estimate_tokens;
use crate::blood::registry;

pub type CancelFlag = Arc<AtomicBool>;

const RESPONSE_TIMEOUT: Duration = Duration::from_secs(90);
const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(90);
const ERROR_BODY_TIMEOUT: Duration = Duration::from_secs(10);
const SSE_MAX_BUFFER_BYTES: usize = 2_000_000;

/// Marca de la instrucción efímera de compactación (el Mock la reconoce).
pub const SUMMARY_INSTRUCTION_MARKER: &str = "RESUME LA CONVERSACIÓN";

#[derive(Clone, Debug)]
pub enum StreamEvent {
    TextDelta(String),
    ReasoningDelta(String),
    ToolCallDelta {
        index: usize,
        id: Option<String>,
        name: Option<String>,
        arguments_delta: String,
    },
    Usage(TokenUsage),
    Done,
}

#[derive(Clone, Debug, Default)]
pub struct StreamOutcome {
    pub usage: TokenUsage,
    pub saw_usage: bool,
}

#[derive(Clone, Debug)]
pub enum LlmError {
    Cancelled,
    Config(String),
    Http { status: u16, message: String },
    Network(String),
    Protocol(String),
}

impl std::fmt::Display for LlmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LlmError::Cancelled => write!(f, "petición cancelada"),
            LlmError::Config(m) => write!(f, "configuración: {m}"),
            LlmError::Http { status, message } => write!(f, "HTTP {status}: {message}"),
            LlmError::Network(m) => write!(f, "error de red: {m}"),
            LlmError::Protocol(m) => write!(f, "respuesta inválida: {m}"),
        }
    }
}

impl std::error::Error for LlmError {}

#[derive(Clone, Debug)]
pub struct ChatRequest {
    pub model: ResolvedModel,
    pub system: String,
    pub project: String,
    pub messages: Vec<Message>,
    pub include_tools: bool,
    pub max_tokens: u32,
    /// Nombres de herramientas deshabilitadas desde Ajustes → Extensiones.
    pub disabled_tools: Vec<String>,
    /// Herramientas MCP de servidores externos habilitados (se añaden al catálogo base).
    pub extra_tools: Vec<crate::agent::mcp::McpToolSpec>,
    /// Identificador estable de la conversación (se envía como
    /// `x-opencode-session` a OpenCode Zen/Go para routing y prompt caching).
    pub session_id: String,
    /// Nivel de esfuerzo de razonamiento solicitado al proveedor:
    /// `None` = no enviar parámetros de razonamiento; `Some("off")` = desactivarlo
    /// explícitamente; `low`/`medium`/`high`/`max`/`minimal`/`xhigh`/`none` =
    /// esfuerzo pedido (el cliente normaliza y hace fallback si el proveedor lo rechaza).
    pub reasoning_effort: Option<String>,
}

struct AttemptError {
    error: LlmError,
    retryable: bool,
    retry_after: Option<Duration>,
}

impl AttemptError {
    fn fatal(error: LlmError) -> Self {
        Self {
            error,
            retryable: false,
            retry_after: None,
        }
    }
}

#[derive(Clone)]
pub struct LlmClient {
    http: reqwest::Client,
}

/// Petición HTTP ya construida y serializada; se reutiliza en reintentos.
struct PreparedRequest {
    url: String,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl LlmClient {
    pub fn new() -> Result<Self, LlmError> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .tcp_nodelay(true)
            .pool_max_idle_per_host(8)
            .user_agent("Kitsune/0.1 (GPUI; Blood harness)")
            .build()
            .map_err(|e| LlmError::Config(format!("no se pudo crear cliente HTTP: {e}")))?;
        Ok(Self { http })
    }

    fn prepare_request(
        &self,
        req: &ChatRequest,
        allow_reasoning: bool,
    ) -> Result<PreparedRequest, LlmError> {
        let (url, headers, body) = if req.model.spec.kind == ProviderKind::Anthropic {
            build_anthropic_request(req, allow_reasoning)
        } else {
            build_openai_request(req, allow_reasoning)
        };
        let body = serde_json::to_vec(&body)
            .map_err(|e| LlmError::Config(format!("no se pudo serializar la petición: {e}")))?;
        Ok(PreparedRequest { url, headers, body })
    }

    pub async fn stream_chat<F>(
        &self,
        req: &ChatRequest,
        cancel: &CancelFlag,
        on_event: &mut F,
    ) -> Result<StreamOutcome, LlmError>
    where
        F: FnMut(StreamEvent) + Send,
    {
        if req.model.mock {
            return self.stream_mock(req, cancel, on_event).await;
        }
        let mut allow_reasoning = true;
        let mut attempt = 0usize;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(LlmError::Cancelled);
            }
            match self
                .stream_once(req, allow_reasoning, cancel, on_event)
                .await
            {
                Ok(outcome) => return Ok(outcome),
                Err(err) => {
                    // Algunos gateways compatibles rechazan `reasoning_effort` /
                    // `thinking` con HTTP 400: reintentar una sola vez sin
                    // parámetros de razonamiento, sin backoff ni consumir intentos.
                    if allow_reasoning
                        && req.reasoning_effort.is_some()
                        && matches!(&err.error, LlmError::Http { status, .. } if *status == 400)
                    {
                        allow_reasoning = false;
                        continue;
                    }
                    if err.retryable && attempt < 2 {
                        let base = Duration::from_millis(800 * (1u64 << attempt));
                        let jitter = Duration::from_millis((attempt as u64 * 173 + 97) % 350);
                        let wait = err
                            .retry_after
                            .unwrap_or(base + jitter)
                            .min(Duration::from_secs(12));
                        attempt += 1;
                        if !sleep_cancel(wait, cancel).await {
                            return Err(LlmError::Cancelled);
                        }
                        continue;
                    }
                    return Err(err.error);
                }
            }
        }
    }

    async fn stream_once<F>(
        &self,
        req: &ChatRequest,
        allow_reasoning: bool,
        cancel: &CancelFlag,
        on_event: &mut F,
    ) -> Result<StreamOutcome, AttemptError>
    where
        F: FnMut(StreamEvent) + Send,
    {
        if req.model.spec.kind == ProviderKind::Mock {
            return self
                .stream_mock(req, cancel, on_event)
                .await
                .map_err(AttemptError::fatal);
        }
        let prepared = self
            .prepare_request(req, allow_reasoning)
            .map_err(AttemptError::fatal)?;

        let anthropic = req.model.spec.kind == ProviderKind::Anthropic;
        let mut builder = self
            .http
            .post(&prepared.url)
            .headers(prepared.headers.clone())
            .body(prepared.body.clone());
        if req.model.base_url.contains("openrouter.ai") {
            builder = builder
                .header("HTTP-Referer", "https://github.com/kitsune-v2")
                .header("X-Title", "Kitsune");
        }
        // OpenCode (Zen/Go) pide una sesión estable por conversación para
        // enrutar de forma consistente y reutilizar la caché de prompt.
        if req.model.base_url.contains("opencode.ai") {
            let session = req.session_id.trim();
            let header_value = if session.is_empty() {
                "ses_kitsune"
            } else {
                session
            };
            builder = builder.header("x-opencode-session", header_value);
        }
        let send_deadline = Instant::now() + RESPONSE_TIMEOUT;
        let send_future = builder.send();
        tokio::pin!(send_future);
        let response = loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(AttemptError::fatal(LlmError::Cancelled));
            }
            let now = Instant::now();
            if now >= send_deadline {
                return Err(AttemptError {
                    error: LlmError::Network(
                        "tiempo de espera agotado esperando la respuesta del proveedor".to_string(),
                    ),
                    retryable: true,
                    retry_after: None,
                });
            }
            let step = (send_deadline - now).min(Duration::from_millis(200));
            tokio::select! {
                res = &mut send_future => break res,
                _ = tokio::time::sleep(step) => {}
            }
        };
        let response = match response {
            Ok(resp) => resp,
            Err(err) => {
                let retryable = !err.is_builder() && !err.is_redirect();
                return Err(AttemptError {
                    error: LlmError::Network(sanitize_error(&err.to_string())),
                    retryable,
                    retry_after: None,
                });
            }
        };

        let status = response.status();
        if !status.is_success() {
            let retry_after = response
                .headers()
                .get(RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<u64>().ok())
                .map(|s| Duration::from_secs(s.min(15)));
            let body_text = tokio::time::timeout(ERROR_BODY_TIMEOUT, response.text())
                .await
                .ok()
                .and_then(|result| result.ok())
                .unwrap_or_default();
            let message = extract_api_error(&body_text);
            let code = status.as_u16();
            let retryable = matches!(code, 408 | 409 | 425 | 429 | 500..=599);
            return Err(AttemptError {
                error: LlmError::Http {
                    status: code,
                    message,
                },
                retryable,
                retry_after,
            });
        }

        let mut stream = response.bytes_stream();
        let mut decoder = SseDecoder::default();
        let mut state = StreamState::default();
        let mut last_activity = Instant::now();

        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(AttemptError::fatal(LlmError::Cancelled));
            }
            if last_activity.elapsed() >= STREAM_IDLE_TIMEOUT {
                return Err(AttemptError::fatal(LlmError::Network(
                    "el stream dejó de recibir datos (timeout de inactividad)".to_string(),
                )));
            }
            // Sondeo de cancelación/inactividad cada 200 ms; los chunks de red
            // despiertan el select de inmediato (sin latencia añadida a los datos).
            let poll = STREAM_IDLE_TIMEOUT
                .saturating_sub(last_activity.elapsed())
                .min(Duration::from_millis(200));
            let next = tokio::select! {
                chunk = stream.next() => chunk,
                _ = tokio::time::sleep(poll) => continue,
            };
            let Some(chunk) = next else {
                break;
            };
            let bytes = match chunk {
                Ok(bytes) => bytes,
                Err(err) => {
                    return Err(AttemptError::fatal(LlmError::Network(sanitize_error(
                        &err.to_string(),
                    ))));
                }
            };
            last_activity = Instant::now();
            decoder.push(&bytes);
            while let Some(block) = decoder.next_block() {
                process_sse_block(&block, anthropic, &mut state, on_event)
                    .map_err(AttemptError::fatal)?;
            }
            if decoder.buffered_len() > SSE_MAX_BUFFER_BYTES {
                return Err(AttemptError::fatal(LlmError::Protocol(
                    "evento SSE demasiado grande".to_string(),
                )));
            }
        }
        if let Some(block) = decoder.finish() {
            process_sse_block(&block, anthropic, &mut state, on_event)
                .map_err(AttemptError::fatal)?;
        }
        if state.saw_usage {
            on_event(StreamEvent::Usage(state.usage.clone()));
        }
        on_event(StreamEvent::Done);
        Ok(StreamOutcome {
            usage: state.usage,
            saw_usage: state.saw_usage,
        })
    }

    async fn stream_mock<F>(
        &self,
        req: &ChatRequest,
        cancel: &CancelFlag,
        on_event: &mut F,
    ) -> Result<StreamOutcome, LlmError>
    where
        F: FnMut(StreamEvent) + Send,
    {
        let last_user = req
            .messages
            .iter()
            .rev()
            .find(|m| m.role == Role::User)
            .map(|m| m.content.clone())
            .unwrap_or_default();
        let is_summary = req
            .messages
            .last()
            .map(|m| m.content.contains(SUMMARY_INSTRUCTION_MARKER))
            .unwrap_or(false);

        if is_summary {
            let summary = format!(
                "## Objetivo\n{user}\n\n## Decisiones y cambios\n- (modo de prueba) Contexto resumido sin llamada a API real.\n- Se conservaron los turnos recientes y el estado del workspace.\n\n## Verificación\n- Sin verificación pendiente en el resumen.\n\n## Próximo paso\n- Continuar la tarea del usuario usando las herramientas disponibles.",
                user = last_user.chars().take(160).collect::<String>()
            );
            emit_mock_reasoning("Resumiendo el contexto anterior…", cancel, on_event).await?;
            emit_text_chunks(&summary, cancel, on_event).await?;
            let usage = TokenUsage {
                input_uncached_tokens: estimate_tokens(&req.system) as u64
                    + estimate_tokens(&req.project) as u64,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                completion_tokens: estimate_tokens(&summary) as u64,
            };
            on_event(StreamEvent::Usage(usage.clone()));
            on_event(StreamEvent::Done);
            return Ok(StreamOutcome {
                usage,
                saw_usage: true,
            });
        }

        let tool_count = req.messages.iter().filter(|m| m.role == Role::Tool).count();
        let last_tool_name = req
            .messages
            .iter()
            .rev()
            .find_map(|m| {
                if m.role == Role::Assistant {
                    m.tool_calls.last().map(|c| c.name.clone())
                } else {
                    None
                }
            })
            .unwrap_or_default();
        let real_user = req
            .messages
            .iter()
            .rev()
            .find(|m| m.role == Role::User && !m.is_internal())
            .map(|m| m.content.to_lowercase())
            .unwrap_or_default();

        if tool_count == 0 {
            emit_mock_reasoning(
                "Modo de prueba: voy a inspeccionar el workspace con herramientas Blood reales antes de responder.",
                cancel,
                on_event,
            )
            .await?;
        } else if tool_count == 1 {
            emit_mock_reasoning(
                "Ya tengo el mapa/resultado; ahora hago una búsqueda concreta para confirmar detalles.",
                cancel,
                on_event,
            )
            .await?;
        } else {
            emit_mock_reasoning(
                "Información suficiente; preparo la respuesta final sin más herramientas.",
                cancel,
                on_event,
            )
            .await?;
        }

        let wants_verify = real_user.contains("verifica")
            || real_user.contains("verify")
            || real_user.contains("check")
            || real_user.contains("test");
        let wants_search = real_user.contains("busca")
            || real_user.contains("grep")
            || real_user.contains("search")
            || real_user.contains("encuentra");

        let mut emitted_args = String::new();
        let mut emitted_text = String::new();
        let mut tool_requested = false;

        if req.include_tools && tool_count == 0 {
            if wants_search {
                let pattern = extract_mock_pattern(&real_user);
                let args = json!({"pattern": pattern, "limit": 15}).to_string();
                emitted_args = args.clone();
                emit_mock_tool_call(1, "blood_grep", &args, cancel, on_event).await?;
            } else {
                let args = json!({"limit": 30}).to_string();
                emitted_args = args.clone();
                emit_mock_tool_call(2, "blood_map", &args, cancel, on_event).await?;
            }
            tool_requested = true;
        } else if req.include_tools && tool_count == 1 {
            let next = if wants_verify && last_tool_name != "blood_verify" {
                Some((
                    "blood_verify",
                    json!({"lang": "auto", "mode": "check"}).to_string(),
                ))
            } else if last_tool_name != "blood_grep" {
                Some((
                    "blood_grep",
                    json!({"pattern": "fn ", "limit": 12}).to_string(),
                ))
            } else {
                None
            };
            if let Some((name, args)) = next {
                emitted_args = args.clone();
                emit_mock_tool_call(3, name, &args, cancel, on_event).await?;
                tool_requested = true;
            }
        }

        if !tool_requested {
            let final_text = if tool_count > 0 {
                format!(
                    "Modo de prueba (kitsune-mock): el bucle agéntico completó {tool_count} llamada(s) a herramientas Blood reales y el streaming funciona de extremo a extremo. Configura OPENAI_API_KEY, ANTHROPIC_API_KEY, NVIDIA_API_KEY u OPENROUTER_API_KEY y selecciona un modelo para conectar la API real."
                )
            } else {
                "Modo de prueba (kitsune-mock): streaming y UI operativos sin consumir API. Configura una API_KEY y elige un modelo real en el selector para trabajo completo.".to_string()
            };
            emit_text_chunks(&final_text, cancel, on_event).await?;
            emitted_text = final_text;
        }

        if cancel.load(Ordering::Relaxed) {
            return Err(LlmError::Cancelled);
        }

        let prompt_est = estimate_tokens(&req.system)
            + estimate_tokens(&req.project)
            + req
                .messages
                .iter()
                .map(|m| m.estimated_tokens())
                .sum::<usize>();
        let completion_est = estimate_tokens(&emitted_text) + estimate_tokens(&emitted_args) + 12;
        let cache_read = if tool_count > 0 {
            (prompt_est as u64 / 2).min(4096)
        } else {
            0
        };
        let usage = TokenUsage {
            input_uncached_tokens: (prompt_est as u64).saturating_sub(cache_read),
            cache_read_tokens: cache_read,
            cache_write_tokens: 0,
            completion_tokens: completion_est as u64,
        };
        on_event(StreamEvent::Usage(usage.clone()));
        on_event(StreamEvent::Done);
        Ok(StreamOutcome {
            usage,
            saw_usage: true,
        })
    }
}

#[derive(Default)]
struct StreamState {
    usage: TokenUsage,
    saw_usage: bool,
}

/// Decodificador SSE incremental a nivel de bytes: tolera multibyte UTF-8
/// partido entre chunks y normaliza `\r\n` / `\r` aunque el par se parta entre
/// dos lecturas de red.
#[derive(Default)]
struct SseDecoder {
    normalized: Vec<u8>,
    /// Prefijo ya consumido por `next_block`; se compacta de forma amortizada
    /// en lugar de hacer `drain` por cada evento.
    head: usize,
    pending_cr: bool,
}

impl SseDecoder {
    fn compact_if_needed(&mut self) {
        if self.head == 0 {
            return;
        }
        if self.head >= self.normalized.len() {
            self.normalized.clear();
            self.head = 0;
        } else if self.head >= 32 * 1024 && self.head * 2 >= self.normalized.len() {
            self.normalized.drain(..self.head);
            self.head = 0;
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        if self.head > 0 {
            self.compact_if_needed();
        }
        // Ruta rápida: sin CR pendiente ni CR en el chunk no hay nada que normalizar.
        if !self.pending_cr && !bytes.contains(&b'\r') {
            self.normalized.extend_from_slice(bytes);
            return;
        }
        let mut start = 0usize;
        if self.pending_cr {
            self.pending_cr = false;
            if bytes[0] == b'\n' {
                start = 1;
            }
        }
        self.normalized.reserve(bytes.len());
        while start < bytes.len() {
            match bytes[start..].iter().position(|&b| b == b'\r') {
                Some(rel) => {
                    let pos = start + rel;
                    self.normalized.extend_from_slice(&bytes[start..pos]);
                    self.normalized.push(b'\n');
                    start = pos + 1;
                    if start < bytes.len() {
                        // El byte siguiente ya está en este chunk: si es '\n'
                        // completa un CRLF; si no, se procesa normalmente.
                        self.pending_cr = false;
                        if bytes[start] == b'\n' {
                            start += 1;
                        }
                    } else {
                        self.pending_cr = true;
                    }
                }
                None => {
                    self.normalized.extend_from_slice(&bytes[start..]);
                    break;
                }
            }
        }
    }

    fn next_block(&mut self) -> Option<String> {
        let rel = self.normalized[self.head..]
            .windows(2)
            .position(|pair| pair == b"\n\n")?;
        let start = self.head;
        let end = start + rel + 2;
        let block = String::from_utf8_lossy(&self.normalized[start..end]).into_owned();
        self.head = end;
        self.compact_if_needed();
        Some(block)
    }

    fn buffered_len(&self) -> usize {
        self.normalized.len().saturating_sub(self.head)
    }

    fn finish(&mut self) -> Option<String> {
        self.pending_cr = false;
        if self.normalized[self.head..]
            .iter()
            .all(|byte| byte.is_ascii_whitespace())
        {
            self.normalized.clear();
            self.head = 0;
            return None;
        }
        let block = if self.head == 0 {
            std::mem::take(&mut self.normalized)
        } else {
            let tail = self.normalized.split_off(self.head);
            self.normalized.clear();
            tail
        };
        self.head = 0;
        Some(String::from_utf8_lossy(&block).into_owned())
    }
}

fn build_openai_request(req: &ChatRequest, allow_reasoning: bool) -> (String, HeaderMap, Value) {
    let mut headers = HeaderMap::new();
    if let Ok(value) = HeaderValue::from_str(&format!("Bearer {}", req.model.api_key)) {
        headers.insert(AUTHORIZATION, value);
    }
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));

    let system_text = if req.project.trim().is_empty() {
        req.system.clone()
    } else {
        format!("{}\n\n{}", req.system, req.project)
    };
    let mut messages: Vec<Value> = vec![json!({"role": "system", "content": system_text})];
    for msg in &req.messages {
        match msg.role {
            Role::User => {
                if msg.attachments.is_empty() {
                    messages.push(json!({"role": "user", "content": msg.content}));
                } else {
                    let mut parts: Vec<Value> = Vec::new();
                    if !msg.content.trim().is_empty() {
                        parts.push(json!({"type": "text", "text": msg.content}));
                    }
                    for attachment in &msg.attachments {
                        if attachment.is_video() {
                            parts.push(json!({
                                "type": "video_url",
                                "video_url": {"url": attachment.data_url()}
                            }));
                        } else {
                            parts.push(json!({
                                "type": "image_url",
                                "image_url": {"url": attachment.data_url()}
                            }));
                        }
                    }
                    messages.push(json!({"role": "user", "content": parts}));
                }
            }
            Role::Assistant => {
                if msg.tool_calls.is_empty() {
                    messages.push(json!({"role": "assistant", "content": msg.content}));
                } else {
                    let calls: Vec<Value> = msg
                        .tool_calls
                        .iter()
                        .map(|c| {
                            json!({
                                "id": c.id,
                                "type": "function",
                                "function": {"name": c.name, "arguments": c.arguments}
                            })
                        })
                        .collect();
                    let content = if msg.content.trim().is_empty() {
                        Value::Null
                    } else {
                        Value::String(msg.content.clone())
                    };
                    messages.push(
                        json!({"role": "assistant", "content": content, "tool_calls": calls}),
                    );
                }
            }
            Role::Tool => {
                let id = msg.tool_call_id.clone().unwrap_or_default();
                messages.push(json!({"role": "tool", "tool_call_id": id, "content": msg.content}));
            }
        }
    }
    let mut body = json!({
        "model": req.model.spec.id,
        "messages": messages,
        "stream": true,
        "stream_options": {"include_usage": true},
        "max_tokens": req.max_tokens,
    });
    if allow_reasoning
        && let Some(raw_effort) = req.reasoning_effort.as_deref()
        && let Some(effort) = normalize_openai_reasoning_effort(raw_effort)
        && let Some(obj) = body.as_object_mut()
    {
        obj.insert("reasoning_effort".to_string(), Value::String(effort));
    }
    let disabled = &req.disabled_tools;
    if req.include_tools
        && let Some(obj) = body.as_object_mut()
    {
        let mut combined: Vec<Value> = registry::openai_tools();
        // Herramientas MCP (servidores externos) en formato OpenAI function calling.
        for tool in &req.extra_tools {
            combined.push(json!({
                "type": "function",
                "function": {
                    "name": tool.name.clone(),
                    "description": tool.description.clone(),
                    "parameters": tool.parameters.clone(),
                }
            }));
        }
        let tools: Vec<Value> = combined
            .into_iter()
            .filter(|tool| {
                let name = tool
                    .pointer("/function/name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                !disabled.iter().any(|d| d == name)
            })
            .collect();
        if !tools.is_empty() {
            obj.insert("tools".to_string(), Value::Array(tools));
            obj.insert("tool_choice".to_string(), Value::String("auto".to_string()));
        }
    }
    // OpenAI oficial: clave estable por conversación para routing y caché de prompt.
    // Solo en api.openai.com para no enviar campos desconocidos a gateways compatibles.
    if req.model.base_url.contains("api.openai.com") {
        let session = req.session_id.trim();
        if !session.is_empty()
            && let Some(obj) = body.as_object_mut()
        {
            obj.insert(
                "prompt_cache_key".to_string(),
                Value::String(session.to_string()),
            );
        }
    }
    let url = format!("{}/chat/completions", req.model.base_url);
    (url, headers, body)
}

/// Normaliza el esfuerzo para APIs OpenAI-compatibles:
/// `off` → `none` (desactivado explícito), `max`/`xhigh` → `high` y el resto
/// en minúsculas tal cual (`minimal`, `low`, `medium`, `high`, `none`).
fn normalize_openai_reasoning_effort(raw: &str) -> Option<String> {
    let effort = raw.trim().to_ascii_lowercase();
    if effort.is_empty() {
        return None;
    }
    let mapped = match effort.as_str() {
        "off" => "none",
        "max" | "xhigh" => "high",
        other => other,
    };
    Some(mapped.to_string())
}

fn build_anthropic_request(req: &ChatRequest, allow_reasoning: bool) -> (String, HeaderMap, Value) {
    let mut headers = HeaderMap::new();
    if let Ok(value) = HeaderValue::from_str(&req.model.api_key) {
        headers.insert(HeaderName::from_static("x-api-key"), value);
    }
    headers.insert(
        HeaderName::from_static("anthropic-version"),
        HeaderValue::from_static("2023-06-01"),
    );
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));

    let system_text = if req.project.trim().is_empty() {
        req.system.clone()
    } else {
        format!("{}\n\n{}", req.system, req.project)
    };
    let system = json!([{
        "type": "text",
        "text": system_text,
        "cache_control": {"type": "ephemeral"}
    }]);

    let mut merged: Vec<(String, Vec<Value>)> = Vec::new();
    let push_blocks = |merged: &mut Vec<(String, Vec<Value>)>, role: &str, blocks: Vec<Value>| {
        if blocks.is_empty() {
            return;
        }
        if let Some((last_role, last_blocks)) = merged.last_mut()
            && last_role == role
        {
            last_blocks.extend(blocks);
            return;
        }
        merged.push((role.to_string(), blocks));
    };

    for msg in &req.messages {
        match msg.role {
            Role::User => {
                let mut blocks: Vec<Value> = Vec::new();
                if !msg.content.trim().is_empty() {
                    blocks.push(json!({"type": "text", "text": msg.content}));
                }
                for attachment in &msg.attachments {
                    match attachment.kind {
                        AttachmentKind::Image => blocks.push(json!({
                            "type": "image",
                            "source": {
                                "type": "base64",
                                "media_type": attachment.mime,
                                "data": attachment.data_base64
                            }
                        })),
                        AttachmentKind::Video => {
                            // Anthropic Messages no acepta vídeo: se omite el
                            // adjunto y, si no hay texto, se deja una nota para
                            // que el mensaje no se descarte.
                            if msg.content.trim().is_empty() {
                                blocks.push(json!({
                                    "type": "text",
                                    "text": format!(
                                        "[Vídeo adjunto no soportado por Anthropic: {}]",
                                        attachment.name
                                    )
                                }));
                            }
                        }
                    }
                }
                push_blocks(&mut merged, "user", blocks);
            }
            Role::Assistant => {
                let mut blocks: Vec<Value> = Vec::new();
                if !msg.content.trim().is_empty() {
                    blocks.push(json!({"type": "text", "text": msg.content}));
                }
                for call in &msg.tool_calls {
                    let input: Value = serde_json::from_str::<Value>(&call.arguments)
                        .ok()
                        .filter(|v: &Value| v.is_object())
                        .unwrap_or_else(|| json!({}));
                    blocks.push(json!({
                        "type": "tool_use",
                        "id": call.id,
                        "name": call.name,
                        "input": input
                    }));
                }
                push_blocks(&mut merged, "assistant", blocks);
            }
            Role::Tool => {
                let id = msg.tool_call_id.clone().unwrap_or_default();
                let block = json!({
                    "type": "tool_result",
                    "tool_use_id": id,
                    "content": msg.content
                });
                push_blocks(&mut merged, "user", vec![block]);
            }
        }
    }

    // Breakpoint de caché en el último bloque del último mensaje.
    if let Some((_, blocks)) = merged.last_mut()
        && let Some(last) = blocks.last_mut()
        && let Some(obj) = last.as_object_mut()
    {
        obj.insert("cache_control".to_string(), json!({"type": "ephemeral"}));
    }

    let messages: Vec<Value> = merged
        .into_iter()
        .map(|(role, blocks)| json!({"role": role, "content": blocks}))
        .collect();

    let mut body = json!({
        "model": req.model.spec.id,
        "max_tokens": req.max_tokens,
        "stream": true,
        "system": system,
        "messages": messages,
    });
    if allow_reasoning && let Some(raw_effort) = req.reasoning_effort.as_deref() {
        let effort = raw_effort.trim().to_ascii_lowercase();
        if !effort.is_empty() && !matches!(effort.as_str(), "off" | "none") {
            // Anthropic exige `max_tokens > budget_tokens`; se amplía el margen
            // de salida lo justo para acomodar el presupuesto de razonamiento.
            let budget: u32 = match effort.as_str() {
                "low" | "minimal" => 1024,
                "medium" => 2048,
                "high" => 4096,
                "max" | "xhigh" => 8192,
                _ => 4096,
            };
            let max_tokens = req.max_tokens.max(budget + 1024).min(16_384);
            if let Some(obj) = body.as_object_mut() {
                obj.insert(
                    "thinking".to_string(),
                    json!({"type": "enabled", "budget_tokens": budget}),
                );
                obj.insert("max_tokens".to_string(), json!(max_tokens));
            }
        }
    }
    let disabled = &req.disabled_tools;
    if req.include_tools
        && let Some(obj) = body.as_object_mut()
    {
        let mut combined: Vec<Value> = registry::anthropic_tools();
        // Herramientas MCP (servidores externos) en formato Anthropic (`input_schema`).
        for tool in &req.extra_tools {
            combined.push(json!({
                "name": tool.name.clone(),
                "description": tool.description.clone(),
                "input_schema": tool.parameters.clone(),
            }));
        }
        // Quitar cualquier `cache_control` previo de la base combinada para
        // reasignarlo solo a la última tool que sobreviva al filtro.
        for tool in &mut combined {
            if let Some(tool_obj) = tool.as_object_mut() {
                tool_obj.remove("cache_control");
            }
        }
        let mut tools: Vec<Value> = combined
            .into_iter()
            .filter(|tool| {
                let name = tool.get("name").and_then(|v| v.as_str()).unwrap_or("");
                !disabled.iter().any(|d| d == name)
            })
            .collect();
        // El marcador debe quedar en la última definición finalmente enviada,
        // no en la última del catálogo si esa herramienta fue deshabilitada.
        if let Some(last) = tools.last_mut()
            && let Some(last_obj) = last.as_object_mut()
        {
            last_obj.insert("cache_control".to_string(), json!({"type": "ephemeral"}));
        }
        if !tools.is_empty() {
            obj.insert("tools".to_string(), Value::Array(tools));
            obj.insert("tool_choice".to_string(), json!({"type": "auto"}));
        }
    }
    let base = req.model.base_url.as_str();
    let url = if base.ends_with("/v1") {
        format!("{base}/messages")
    } else {
        format!("{base}/v1/messages")
    };
    (url, headers, body)
}

/// Procesa un bloque SSE completo. Devuelve `true` si el stream terminó (`[DONE]`/`message_stop`).
fn process_sse_block<F>(
    block: &str,
    anthropic: bool,
    state: &mut StreamState,
    on_event: &mut F,
) -> Result<bool, LlmError>
where
    F: FnMut(StreamEvent),
{
    let mut data_lines: Vec<&str> = Vec::new();
    for line in block.lines() {
        let line = line.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix("data:") {
            data_lines.push(rest.strip_prefix(' ').unwrap_or(rest));
        }
    }
    if data_lines.is_empty() {
        return Ok(false);
    }
    let data = data_lines.join("\n");
    let data = data.trim();
    if data.is_empty() {
        return Ok(false);
    }
    if data == "[DONE]" {
        return Ok(true);
    }
    let value: Value = match serde_json::from_str(data) {
        Ok(v) => v,
        Err(err) => {
            let trimmed = data.trim_start();
            if trimmed.starts_with('{') || trimmed.starts_with('[') {
                return Err(LlmError::Protocol(format!(
                    "JSON SSE inválido: {}",
                    truncate(&err.to_string(), 160)
                )));
            }
            return Ok(false);
        }
    };
    if anthropic {
        handle_anthropic_event(&value, state, on_event)
    } else {
        handle_openai_event(&value, state, on_event)
    }
}

fn handle_openai_event<F>(
    value: &Value,
    state: &mut StreamState,
    on_event: &mut F,
) -> Result<bool, LlmError>
where
    F: FnMut(StreamEvent),
{
    if let Some(error) = value.get("error") {
        let message = error
            .get("message")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| error.to_string());
        return Err(LlmError::Protocol(format!(
            "proveedor: {}",
            truncate(&message, 400)
        )));
    }
    if let Some(usage) = value.get("usage").filter(|v| v.is_object()) {
        let prompt_tokens = usage.get("prompt_tokens").and_then(|v| v.as_u64());
        let completion_tokens = usage.get("completion_tokens").and_then(|v| v.as_u64());
        let cached = usage
            .get("prompt_tokens_details")
            .and_then(|d| d.get("cached_tokens"))
            .and_then(|v| v.as_u64())
            .or_else(|| {
                usage
                    .get("prompt_cache_hit_tokens")
                    .and_then(|v| v.as_u64())
            });
        if let Some(prompt) = prompt_tokens {
            let cached_tokens = cached.unwrap_or(0).min(prompt);
            state.usage.input_uncached_tokens = prompt.saturating_sub(cached_tokens);
            state.usage.cache_read_tokens = cached_tokens;
        } else if let Some(cached_tokens) = cached {
            state.usage.cache_read_tokens = cached_tokens;
        }
        if let Some(completion) = completion_tokens {
            state.usage.completion_tokens = completion;
        }
        if prompt_tokens.is_some() || completion_tokens.is_some() || cached.is_some() {
            state.saw_usage = true;
        }
    }
    if let Some(choices) = value.get("choices").and_then(|v| v.as_array()) {
        for choice in choices {
            let Some(delta) = choice.get("delta") else {
                continue;
            };
            if let Some(content) = delta.get("content").and_then(|v| v.as_str())
                && !content.is_empty()
            {
                on_event(StreamEvent::TextDelta(content.to_string()));
            }
            let reasoning = delta
                .get("reasoning_content")
                .and_then(|v| v.as_str())
                .or_else(|| delta.get("reasoning").and_then(|v| v.as_str()));
            if let Some(reasoning) = reasoning
                && !reasoning.is_empty()
            {
                on_event(StreamEvent::ReasoningDelta(reasoning.to_string()));
            }
            if let Some(tool_calls) = delta.get("tool_calls").and_then(|v| v.as_array()) {
                for call in tool_calls {
                    let index = call.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                    let id = call
                        .get("id")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(|s| s.to_string());
                    let function = call.get("function");
                    let name = function
                        .and_then(|f| f.get("name"))
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(|s| s.to_string());
                    let args = function
                        .and_then(|f| f.get("arguments"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    if id.is_some() || name.is_some() || !args.is_empty() {
                        on_event(StreamEvent::ToolCallDelta {
                            index,
                            id,
                            name,
                            arguments_delta: args,
                        });
                    }
                }
            }
        }
    }
    Ok(false)
}

fn handle_anthropic_event<F>(
    value: &Value,
    state: &mut StreamState,
    on_event: &mut F,
) -> Result<bool, LlmError>
where
    F: FnMut(StreamEvent),
{
    let kind = value.get("type").and_then(|v| v.as_str()).unwrap_or("");
    match kind {
        "message_start" => {
            if let Some(usage) = value.get("message").and_then(|m| m.get("usage")) {
                let input = usage
                    .get("input_tokens")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let cache_read = usage
                    .get("cache_read_input_tokens")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let cache_write = usage
                    .get("cache_creation_input_tokens")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let out = usage
                    .get("output_tokens")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                state.usage.input_uncached_tokens = input;
                state.usage.cache_read_tokens = cache_read;
                state.usage.cache_write_tokens = cache_write;
                state.usage.completion_tokens = out;
                state.saw_usage = true;
            }
        }
        "content_block_start" => {
            if let Some(block) = value.get("content_block")
                && block.get("type").and_then(|v| v.as_str()) == Some("tool_use")
            {
                let index = value.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                let id = block
                    .get("id")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                let name = block
                    .get("name")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                on_event(StreamEvent::ToolCallDelta {
                    index,
                    id,
                    name,
                    arguments_delta: String::new(),
                });
            }
        }
        "content_block_delta" => {
            if let Some(delta) = value.get("delta") {
                match delta.get("type").and_then(|v| v.as_str()).unwrap_or("") {
                    "text_delta" => {
                        if let Some(text) = delta.get("text").and_then(|v| v.as_str())
                            && !text.is_empty()
                        {
                            on_event(StreamEvent::TextDelta(text.to_string()));
                        }
                    }
                    "thinking_delta" => {
                        if let Some(text) = delta.get("thinking").and_then(|v| v.as_str())
                            && !text.is_empty()
                        {
                            on_event(StreamEvent::ReasoningDelta(text.to_string()));
                        }
                    }
                    "input_json_delta" => {
                        let index =
                            value.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                        let partial = delta
                            .get("partial_json")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        if !partial.is_empty() {
                            on_event(StreamEvent::ToolCallDelta {
                                index,
                                id: None,
                                name: None,
                                arguments_delta: partial,
                            });
                        }
                    }
                    _ => {}
                }
            }
        }
        "message_delta" => {
            if let Some(usage) = value.get("usage") {
                if let Some(out) = usage.get("output_tokens").and_then(|v| v.as_u64()) {
                    state.usage.completion_tokens = out;
                }
                if let Some(input) = usage.get("input_tokens").and_then(|v| v.as_u64()) {
                    state.usage.input_uncached_tokens = input;
                }
                if let Some(cr) = usage
                    .get("cache_read_input_tokens")
                    .and_then(|v| v.as_u64())
                {
                    state.usage.cache_read_tokens = cr;
                }
                if let Some(cw) = usage
                    .get("cache_creation_input_tokens")
                    .and_then(|v| v.as_u64())
                {
                    state.usage.cache_write_tokens = cw;
                }
                state.saw_usage = true;
            }
        }
        "message_stop" => {
            return Ok(true);
        }
        "error" => {
            let message = value
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(|v| v.as_str())
                .unwrap_or("error de Anthropic");
            return Err(LlmError::Protocol(format!(
                "proveedor: {}",
                truncate(message, 400)
            )));
        }
        _ => {}
    }
    Ok(false)
}

fn extract_api_error(body: &str) -> String {
    if let Ok(value) = serde_json::from_str::<Value>(body) {
        if let Some(message) = value
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(|v| v.as_str())
        {
            return truncate(message, 600);
        }
        if let Some(message) = value.get("message").and_then(|v| v.as_str()) {
            return truncate(message, 600);
        }
    }
    let trimmed = body.trim();
    if trimmed.is_empty() {
        "(sin cuerpo de error)".to_string()
    } else {
        truncate(trimmed, 600)
    }
}

fn sanitize_error(message: &str) -> String {
    // Los errores de reqwest no contienen cabeceras, pero recortamos por seguridad.
    truncate(&message.replace('\n', " "), 400)
}

fn truncate(s: &str, max: usize) -> String {
    let mut out: String = s.chars().take(max).collect();
    if s.chars().count() > max {
        out.push('…');
    }
    out
}

async fn sleep_cancel(duration: Duration, cancel: &CancelFlag) -> bool {
    let deadline = Instant::now() + duration;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return false;
        }
        let now = Instant::now();
        if now >= deadline {
            return true;
        }
        let remaining = deadline - now;
        tokio::time::sleep(remaining.min(Duration::from_millis(60))).await;
    }
}

fn extract_mock_pattern(user_lower: &str) -> String {
    for quote in ['"', '\'', '`'] {
        if let Some(start) = user_lower.find(quote)
            && let Some(end_rel) = user_lower[start + 1..].find(quote)
        {
            let candidate = &user_lower[start + 1..start + 1 + end_rel];
            if !candidate.trim().is_empty() && candidate.chars().count() <= 80 {
                return candidate.trim().to_string();
            }
        }
    }
    let markers = ["busca ", "grep ", "search ", "encuentra "];
    for marker in markers {
        if let Some(pos) = user_lower.find(marker) {
            let rest = user_lower[pos + marker.len()..].trim();
            let token: String = rest
                .chars()
                .take_while(|c| !c.is_whitespace() && *c != ',' && *c != '.')
                .take(60)
                .collect();
            if token.len() >= 2 {
                return token;
            }
        }
    }
    "fn ".to_string()
}

async fn emit_mock_reasoning<F>(
    text: &str,
    cancel: &CancelFlag,
    on_event: &mut F,
) -> Result<(), LlmError>
where
    F: FnMut(StreamEvent),
{
    let chars: Vec<char> = text.chars().collect();
    for chunk in chars.chunks(22) {
        if cancel.load(Ordering::Relaxed) {
            return Err(LlmError::Cancelled);
        }
        let part: String = chunk.iter().collect();
        on_event(StreamEvent::ReasoningDelta(part));
        tokio::time::sleep(Duration::from_millis(12)).await;
    }
    Ok(())
}

async fn emit_text_chunks<F>(
    text: &str,
    cancel: &CancelFlag,
    on_event: &mut F,
) -> Result<(), LlmError>
where
    F: FnMut(StreamEvent),
{
    let chars: Vec<char> = text.chars().collect();
    for chunk in chars.chunks(14) {
        if cancel.load(Ordering::Relaxed) {
            return Err(LlmError::Cancelled);
        }
        let part: String = chunk.iter().collect();
        on_event(StreamEvent::TextDelta(part));
        tokio::time::sleep(Duration::from_millis(14)).await;
    }
    Ok(())
}

async fn emit_mock_tool_call<F>(
    seq: usize,
    name: &str,
    args: &str,
    cancel: &CancelFlag,
    on_event: &mut F,
) -> Result<(), LlmError>
where
    F: FnMut(StreamEvent),
{
    if cancel.load(Ordering::Relaxed) {
        return Err(LlmError::Cancelled);
    }
    tokio::time::sleep(Duration::from_millis(20)).await;
    on_event(StreamEvent::ToolCallDelta {
        index: 0,
        id: Some(format!("mock_call_{seq}")),
        name: Some(name.to_string()),
        arguments_delta: String::new(),
    });
    // Partir argumentos en dos trozos para probar el parser incremental.
    let mid = args.len() / 2;
    let split_at = args
        .char_indices()
        .map(|(i, _)| i)
        .find(|i| *i >= mid)
        .unwrap_or(args.len());
    let (a, b) = args.split_at(split_at);
    if !a.is_empty() {
        on_event(StreamEvent::ToolCallDelta {
            index: 0,
            id: None,
            name: None,
            arguments_delta: a.to_string(),
        });
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    if !b.is_empty() {
        on_event(StreamEvent::ToolCallDelta {
            index: 0,
            id: None,
            name: None,
            arguments_delta: b.to_string(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::models::{ModelSpec, ProviderKind};

    fn mock_request() -> ChatRequest {
        let spec = ModelSpec {
            id: "kitsune-mock".into(),
            display: "mock".into(),
            provider_label: "Mock".into(),
            kind: ProviderKind::Mock,
            key_env: "",
            base_url_env: "",
            default_base_url: String::new(),
            context_window: 128_000,
            max_output: 4096,
            input_per_m: 0.0,
            output_per_m: 0.0,
            cache_read_mult: 0.0,
            cache_write_mult: 0.0,
            reasoning: false,
            vision: false,
            video: false,
            tool_call: true,
            reasoning_efforts: Vec::new(),
        };
        ChatRequest {
            model: ResolvedModel {
                spec,
                api_key: String::new(),
                base_url: String::new(),
                mock: true,
            },
            system: "sys".into(),
            project: "proj".into(),
            messages: vec![Message::user("hola")],
            include_tools: true,
            max_tokens: 1024,
            disabled_tools: Vec::new(),
            extra_tools: Vec::new(),
            session_id: "ses_test".into(),
            reasoning_effort: None,
        }
    }

    #[tokio::test]
    async fn mock_emite_tool_call_y_texto() {
        let client = match LlmClient::new() {
            Ok(c) => c,
            Err(_) => return,
        };
        let cancel: CancelFlag = Arc::new(AtomicBool::new(false));
        let mut events: Vec<String> = Vec::new();
        let outcome = client
            .stream_chat(&mock_request(), &cancel, &mut |ev| match ev {
                StreamEvent::ReasoningDelta(_) => events.push("reasoning".into()),
                StreamEvent::TextDelta(t) => events.push(format!("text:{t}")),
                StreamEvent::ToolCallDelta { name, .. } => {
                    events.push(format!("tool:{name:?}"));
                }
                StreamEvent::Usage(_) => events.push("usage".into()),
                StreamEvent::Done => events.push("done".into()),
            })
            .await;
        let outcome = match outcome {
            Ok(o) => o,
            Err(e) => panic!("mock falló: {e}"),
        };
        assert!(outcome.saw_usage);
        assert!(events.iter().any(|e| e == "tool:Some(\"blood_map\")"));
        assert!(events.iter().any(|e| e == "done"));
    }

    #[tokio::test]
    async fn mock_tras_tool_resultado_final() {
        let client = match LlmClient::new() {
            Ok(c) => c,
            Err(_) => return,
        };
        let cancel: CancelFlag = Arc::new(AtomicBool::new(false));
        let mut req = mock_request();
        req.messages.push(Message::assistant(
            "",
            None,
            vec![crate::agent::context::ToolCall {
                id: "mock_call_2".into(),
                name: "blood_map".into(),
                arguments: "{\"limit\":30}".into(),
            }],
        ));
        req.messages.push(Message::tool("mock_call_2", "mapa"));
        req.messages.push(Message::assistant(
            "",
            None,
            vec![crate::agent::context::ToolCall {
                id: "mock_call_3".into(),
                name: "blood_grep".into(),
                arguments: "{\"pattern\":\"fn \"}".into(),
            }],
        ));
        req.messages.push(Message::tool("mock_call_3", "grep"));
        let mut text = String::new();
        let outcome = client
            .stream_chat(&req, &cancel, &mut |ev| {
                if let StreamEvent::TextDelta(t) = ev {
                    text.push_str(&t);
                }
            })
            .await;
        assert!(outcome.is_ok());
        assert!(text.contains("Modo de prueba"));
    }

    #[test]
    fn construye_mensajes_anthropic_alternados() {
        let spec = ModelSpec {
            id: "claude-sonnet-4-5".into(),
            display: "c".into(),
            provider_label: "Anthropic".into(),
            kind: ProviderKind::Anthropic,
            key_env: "X",
            base_url_env: "Y",
            default_base_url: "https://api.anthropic.com".into(),
            context_window: 200_000,
            max_output: 8192,
            input_per_m: 3.0,
            output_per_m: 15.0,
            cache_read_mult: 0.1,
            cache_write_mult: 1.25,
            reasoning: false,
            vision: false,
            video: false,
            tool_call: true,
            reasoning_efforts: Vec::new(),
        };
        let req = ChatRequest {
            model: ResolvedModel {
                spec,
                api_key: "k".into(),
                base_url: "https://api.anthropic.com".into(),
                mock: false,
            },
            system: "sys".into(),
            project: "proj".into(),
            messages: vec![
                Message::user("hola"),
                Message::assistant(
                    "",
                    None,
                    vec![crate::agent::context::ToolCall {
                        id: "t1".into(),
                        name: "blood_map".into(),
                        arguments: "{\"limit\":10}".into(),
                    }],
                ),
                Message::tool("t1", "mapa"),
                Message::user("sigue"),
            ],
            include_tools: true,
            max_tokens: 4096,
            disabled_tools: Vec::new(),
            extra_tools: Vec::new(),
            session_id: "ses_test".into(),
            reasoning_effort: None,
        };
        let (url, _headers, body) = build_anthropic_request(&req, true);
        assert!(url.ends_with("/v1/messages"));
        let messages = body
            .get("messages")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        assert_eq!(
            messages.len(),
            3,
            "user / assistant(tool_use) / user(tool_result + texto)"
        );
        assert_eq!(
            messages[0].get("role").and_then(|v| v.as_str()),
            Some("user")
        );
        assert_eq!(
            messages[1].get("role").and_then(|v| v.as_str()),
            Some("assistant")
        );
        assert_eq!(
            messages[2].get("role").and_then(|v| v.as_str()),
            Some("user")
        );
        let tool_results = messages[2]
            .get("content")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        assert!(
            tool_results
                .iter()
                .any(|b| b.get("type").and_then(|v| v.as_str()) == Some("tool_result"))
        );
        assert!(
            tool_results
                .iter()
                .any(|b| b.get("type").and_then(|v| v.as_str()) == Some("text")
                    && b.get("text").and_then(|v| v.as_str()) == Some("sigue"))
        );
        assert!(
            messages[2]
                .get("content")
                .and_then(|v| v.as_array())
                .and_then(|blocks| blocks.last())
                .and_then(|b| b.get("cache_control"))
                .is_some()
        );
        assert!(body.get("tools").is_some());
    }

    fn anthropic_request(disabled: Vec<String>) -> ChatRequest {
        let spec = ModelSpec {
            id: "claude-sonnet-4-5".into(),
            display: "c".into(),
            provider_label: "Anthropic".into(),
            kind: ProviderKind::Anthropic,
            key_env: "X",
            base_url_env: "Y",
            default_base_url: "https://api.anthropic.com".into(),
            context_window: 200_000,
            max_output: 8192,
            input_per_m: 3.0,
            output_per_m: 15.0,
            cache_read_mult: 0.1,
            cache_write_mult: 1.25,
            reasoning: false,
            vision: false,
            video: false,
            tool_call: true,
            reasoning_efforts: Vec::new(),
        };
        ChatRequest {
            model: ResolvedModel {
                spec,
                api_key: "k".into(),
                base_url: "https://api.anthropic.com".into(),
                mock: false,
            },
            system: "sys".into(),
            project: "proj".into(),
            messages: vec![Message::user("hola")],
            include_tools: true,
            max_tokens: 4096,
            disabled_tools: disabled,
            extra_tools: Vec::new(),
            session_id: "ses_test".into(),
            reasoning_effort: None,
        }
    }

    fn mcp_spec(name: &str, description: &str) -> crate::agent::mcp::McpToolSpec {
        crate::agent::mcp::McpToolSpec {
            name: name.to_string(),
            description: description.to_string(),
            parameters: json!({
                "type": "object",
                "properties": {"q": {"type": "string"}},
                "required": ["q"]
            }),
        }
    }

    fn openai_request(
        disabled: Vec<String>,
        extra: Vec<crate::agent::mcp::McpToolSpec>,
    ) -> ChatRequest {
        let spec = ModelSpec {
            id: "gpt-test".into(),
            display: "g".into(),
            provider_label: "OpenAI".into(),
            kind: ProviderKind::OpenAiCompatible,
            key_env: "X",
            base_url_env: "Y",
            default_base_url: "https://api.openai.com/v1".into(),
            context_window: 128_000,
            max_output: 4096,
            input_per_m: 0.0,
            output_per_m: 0.0,
            cache_read_mult: 0.0,
            cache_write_mult: 0.0,
            reasoning: false,
            vision: false,
            video: false,
            tool_call: true,
            reasoning_efforts: Vec::new(),
        };
        ChatRequest {
            model: ResolvedModel {
                spec,
                api_key: "k".into(),
                base_url: "https://api.openai.com/v1".into(),
                mock: false,
            },
            system: "sys".into(),
            project: "proj".into(),
            messages: vec![Message::user("hola")],
            include_tools: true,
            max_tokens: 4096,
            disabled_tools: disabled,
            extra_tools: extra,
            session_id: "ses_test".into(),
            reasoning_effort: None,
        }
    }

    #[test]
    fn openai_extra_tools_mcp_aparecen_y_respetan_disabled_tools() {
        let req = openai_request(
            vec!["mcp__demo__off".into()],
            vec![
                mcp_spec("mcp__demo__ping", "ping externo"),
                mcp_spec("mcp__demo__off", "deshabilitada"),
            ],
        );
        let (_url, _headers, body) = build_openai_request(&req, true);
        let tools = body
            .get("tools")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let names: Vec<String> = tools
            .iter()
            .filter_map(|t| {
                t.pointer("/function/name")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
            })
            .collect();
        assert!(
            names.iter().any(|n| n == "mcp__demo__ping"),
            "la tool MCP habilitada debe enviarse: {names:?}"
        );
        assert!(
            !names.iter().any(|n| n == "mcp__demo__off"),
            "la tool MCP deshabilitada no debe enviarse: {names:?}"
        );
        let ping = tools
            .iter()
            .find(|t| {
                t.pointer("/function/name").and_then(|v| v.as_str()) == Some("mcp__demo__ping")
            })
            .expect("tool MCP presente");
        assert_eq!(ping.get("type").and_then(|v| v.as_str()), Some("function"));
        assert_eq!(
            ping.pointer("/function/description")
                .and_then(|v| v.as_str()),
            Some("ping externo")
        );
        assert!(
            ping.pointer("/function/parameters")
                .and_then(|v| v.get("properties"))
                .is_some()
        );
        // El catálogo base sigue presente junto a las tools MCP.
        assert!(names.iter().any(|n| n == "blood_map"));
    }

    #[test]
    fn anthropic_extra_tools_cache_control_solo_en_ultima() {
        let mut req = anthropic_request(Vec::new());
        req.extra_tools = vec![
            mcp_spec("mcp__demo__a", "tool a"),
            mcp_spec("mcp__demo__b", "tool b"),
        ];
        let (_url, _headers, body) = build_anthropic_request(&req, true);
        let tools = body
            .get("tools")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        assert!(tools.len() > 2, "catálogo base + 2 MCP");
        let cache_positions: Vec<usize> = tools
            .iter()
            .enumerate()
            .filter(|(_, t)| t.get("cache_control").is_some())
            .map(|(i, _)| i)
            .collect();
        assert_eq!(
            cache_positions,
            vec![tools.len() - 1],
            "solo la última tool debe llevar cache_control"
        );
        let last = tools.last().expect("última tool");
        assert_eq!(
            last.get("name").and_then(|v| v.as_str()),
            Some("mcp__demo__b")
        );
        assert_eq!(
            last.get("description").and_then(|v| v.as_str()),
            Some("tool b")
        );
        assert!(last.get("input_schema").is_some());
        assert_eq!(
            last.get("cache_control")
                .and_then(|v| v.get("type"))
                .and_then(|v| v.as_str()),
            Some("ephemeral")
        );

        // Si la última MCP se deshabilita, el marcador pasa a la anterior.
        req.disabled_tools = vec!["mcp__demo__b".into()];
        let (_url, _headers, body) = build_anthropic_request(&req, true);
        let tools = body
            .get("tools")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        assert!(!tools.is_empty());
        let cache_positions: Vec<usize> = tools
            .iter()
            .enumerate()
            .filter(|(_, t)| t.get("cache_control").is_some())
            .map(|(i, _)| i)
            .collect();
        assert_eq!(cache_positions, vec![tools.len() - 1]);
        assert_eq!(
            tools
                .last()
                .and_then(|t| t.get("name"))
                .and_then(|v| v.as_str()),
            Some("mcp__demo__a")
        );
    }

    #[test]
    fn anthropic_cache_control_queda_en_ultima_tool_filtrada() {
        let req = anthropic_request(vec!["blood_run".into(), "blood_verify".into()]);
        let (_url, _headers, body) = build_anthropic_request(&req, true);
        let tools = body
            .get("tools")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        assert!(!tools.is_empty());
        assert!(
            !tools
                .iter()
                .any(|t| t.get("name").and_then(|v| v.as_str()) == Some("blood_run"))
        );
        for tool in &tools[..tools.len() - 1] {
            assert!(tool.get("cache_control").is_none());
        }
        assert!(
            tools.last().and_then(|t| t.get("cache_control")).is_some(),
            "la última tool enviada debe llevar el breakpoint de caché"
        );
    }

    #[test]
    fn sse_decoder_soporta_utf8_y_crlf_partidos() {
        let mut decoder = SseDecoder::default();
        let event = "data: {\"choices\":[{\"delta\":{\"content\":\"holé\"}}]}\r\n\r\n";
        let bytes = event.as_bytes();
        // Cortar en medio del multibyte 'é' (0xC3 0xA9) y en medio de CRLF.
        let split_utf8 = event.find('é').map(|i| i + 1).unwrap_or(bytes.len());
        let split_crlf = event.find("\r\n").map(|i| i + 1).unwrap_or(bytes.len());
        for chunk in [
            &bytes[..split_utf8.min(bytes.len())],
            &bytes[split_utf8.min(bytes.len())..split_crlf.max(split_utf8).min(bytes.len())],
            &bytes[split_crlf.max(split_utf8).min(bytes.len())..],
        ] {
            decoder.push(chunk);
        }
        let mut blocks = Vec::new();
        while let Some(block) = decoder.next_block() {
            blocks.push(block);
        }
        assert_eq!(blocks.len(), 1);
        let mut state = StreamState::default();
        let mut deltas = Vec::new();
        let done = process_sse_block(&blocks[0], false, &mut state, &mut |ev| {
            if let StreamEvent::TextDelta(t) = ev {
                deltas.push(t);
            }
        })
        .expect("bloque válido");
        assert!(!done);
        assert_eq!(deltas, vec!["holé".to_string()]);
    }

    #[test]
    fn sse_decoder_procesa_varios_eventos_y_cola_final() {
        let mut decoder = SseDecoder::default();
        decoder.push(b"data: {\"choices\":[{\"delta\":{\"content\":\"a\"}}]}\n\ndata: [DONE]");
        let mut state = StreamState::default();
        let mut text = String::new();
        while let Some(block) = decoder.next_block() {
            process_sse_block(&block, false, &mut state, &mut |ev| {
                if let StreamEvent::TextDelta(t) = ev {
                    text.push_str(&t);
                }
            })
            .expect("bloque");
        }
        let tail = decoder.finish().expect("cola sin delimitador final");
        let done = process_sse_block(&tail, false, &mut state, &mut |_| {}).expect("cola válida");
        assert_eq!(text, "a");
        assert!(done, "[DONE] marca fin");
    }

    #[test]
    fn sse_decoder_crlf_cr_y_lf_entre_chunks() {
        // CRLF partido entre chunks -> un solo '\n'.
        let mut decoder = SseDecoder::default();
        decoder.push(b"data: 1\r");
        assert_eq!(decoder.buffered_len(), 8);
        decoder.push(b"\n\r");
        assert_eq!(decoder.buffered_len(), 9);
        decoder.push(b"\n");
        assert_eq!(decoder.next_block().as_deref(), Some("data: 1\n\n"));
        assert_eq!(decoder.buffered_len(), 0);
        assert!(decoder.next_block().is_none());

        // CR aislado y CRLF en el mismo chunk se normalizan a '\n'.
        let mut decoder = SseDecoder::default();
        decoder.push(b"data: a\rb\r\nc\r\n\r\n");
        assert_eq!(decoder.next_block().as_deref(), Some("data: a\nb\nc\n\n"));

        // CR pendiente al final de un chunk seguido de otro CR al inicio del siguiente.
        let mut decoder = SseDecoder::default();
        decoder.push(b"data: x\r");
        decoder.push(b"\r\n\r\n");
        assert_eq!(decoder.next_block().as_deref(), Some("data: x\n\n"));
        assert_eq!(decoder.buffered_len(), 1);
        assert!(decoder.finish().is_none());
        assert_eq!(decoder.buffered_len(), 0);
    }

    #[test]
    fn sse_decoder_varios_eventos_por_chunk_y_cola_con_cr() {
        let mut decoder = SseDecoder::default();
        decoder.push(b"data: 1\n\ndata: 2\n\ndata: 3\n\ndata: cola\r");
        assert_eq!(decoder.next_block().as_deref(), Some("data: 1\n\n"));
        assert_eq!(decoder.next_block().as_deref(), Some("data: 2\n\n"));
        assert_eq!(decoder.next_block().as_deref(), Some("data: 3\n\n"));
        assert_eq!(decoder.buffered_len(), "data: cola\n".len());
        assert_eq!(decoder.next_block(), None);
        assert_eq!(decoder.finish().as_deref(), Some("data: cola\n"));
        assert_eq!(decoder.buffered_len(), 0);
        assert!(decoder.finish().is_none());

        // Un buffer solo con espacios no produce bloque final.
        let mut decoder = SseDecoder::default();
        decoder.push(b" \r\n");
        assert!(decoder.next_block().is_none());
        assert!(decoder.finish().is_none());
        assert_eq!(decoder.buffered_len(), 0);
    }

    #[test]
    fn sse_decoder_muchos_eventos_en_un_chunk() {
        let mut decoder = SseDecoder::default();
        let mut payload = String::new();
        for i in 0..2000 {
            payload.push_str(&format!("data: {{\"n\":{i}}}\n\n"));
        }
        decoder.push(payload.as_bytes());
        let mut count = 0usize;
        while let Some(block) = decoder.next_block() {
            assert!(block.starts_with("data: "));
            assert!(block.ends_with("\n\n"));
            count += 1;
        }
        assert_eq!(count, 2000);
        assert_eq!(decoder.buffered_len(), 0);
        assert!(decoder.finish().is_none());
    }

    #[test]
    fn openai_prompt_cache_key_solo_en_endpoint_oficial() {
        let req = openai_request(Vec::new(), Vec::new());
        let (_url, _headers, body) = build_openai_request(&req, true);
        assert_eq!(
            body.get("prompt_cache_key").and_then(|v| v.as_str()),
            Some("ses_test")
        );

        let mut other = openai_request(Vec::new(), Vec::new());
        other.model.base_url = "https://gateway.example.com/v1".into();
        let (_url, _headers, body) = build_openai_request(&other, true);
        assert!(body.get("prompt_cache_key").is_none());

        let mut empty = openai_request(Vec::new(), Vec::new());
        empty.session_id = "   ".into();
        let (_url, _headers, body) = build_openai_request(&empty, true);
        assert!(body.get("prompt_cache_key").is_none());
    }

    #[test]
    fn sse_json_truncado_es_error_de_protocolo() {
        let mut state = StreamState::default();
        let mut events = Vec::new();
        let err = process_sse_block(
            "data: {\"choices\":[{\"delta\":",
            false,
            &mut state,
            &mut |ev| events.push(format!("{ev:?}")),
        )
        .expect_err("JSON truncado debe fallar");
        assert!(matches!(err, LlmError::Protocol(_)));
        // Un latido de texto plano no rompe el stream.
        assert!(process_sse_block("data: ping", false, &mut state, &mut |_| {}).is_ok());
    }

    #[test]
    fn usage_openai_parcial_no_pisa_tokens_previos() {
        let mut state = StreamState::default();
        let mut events = Vec::new();
        let mut on_event = |ev: StreamEvent| {
            if let StreamEvent::Usage(u) = ev {
                events.push(u);
            }
        };
        handle_openai_event(
            &json!({
                "usage": {
                    "prompt_tokens": 100,
                    "completion_tokens": 5,
                    "prompt_tokens_details": {"cached_tokens": 20}
                }
            }),
            &mut state,
            &mut on_event,
        )
        .expect("evento válido");
        assert_eq!(state.usage.input_uncached_tokens, 80);
        assert_eq!(state.usage.cache_read_tokens, 20);
        assert_eq!(state.usage.completion_tokens, 5);
        assert!(state.saw_usage);

        handle_openai_event(
            &json!({"usage": {"completion_tokens": 9}}),
            &mut state,
            &mut on_event,
        )
        .expect("evento válido");
        assert_eq!(state.usage.input_uncached_tokens, 80);
        assert_eq!(state.usage.cache_read_tokens, 20);
        assert_eq!(state.usage.completion_tokens, 9);
    }

    #[test]
    fn mensajes_anthropic_terminan_sin_emitir_done_antes_de_usage() {
        let mut state = StreamState::default();
        let mut events = Vec::new();
        let done =
            handle_anthropic_event(&json!({"type": "message_stop"}), &mut state, &mut |ev| {
                events.push(format!("{ev:?}"))
            })
            .expect("message_stop válido");
        assert!(done);
        assert!(events.is_empty(), "Done se emite al final tras Usage");
    }

    #[test]
    fn openai_incluye_reasoning_effort_y_normaliza() {
        let mut req = openai_request(Vec::new(), Vec::new());
        // Sin esfuerzo pedido no se envía el campo.
        let (_url, _headers, body) = build_openai_request(&req, true);
        assert!(body.get("reasoning_effort").is_none());

        req.reasoning_effort = Some("HIGH".into());
        let (_url, _headers, body) = build_openai_request(&req, true);
        assert_eq!(
            body.get("reasoning_effort").and_then(|v| v.as_str()),
            Some("high")
        );
        // allow_reasoning=false omite el campo aunque se haya pedido esfuerzo.
        let (_url, _headers, body) = build_openai_request(&req, false);
        assert!(body.get("reasoning_effort").is_none());

        req.reasoning_effort = Some("off".into());
        let (_url, _headers, body) = build_openai_request(&req, true);
        assert_eq!(
            body.get("reasoning_effort").and_then(|v| v.as_str()),
            Some("none")
        );

        req.reasoning_effort = Some("max".into());
        let (_url, _headers, body) = build_openai_request(&req, true);
        assert_eq!(
            body.get("reasoning_effort").and_then(|v| v.as_str()),
            Some("high")
        );

        req.reasoning_effort = Some("minimal".into());
        let (_url, _headers, body) = build_openai_request(&req, true);
        assert_eq!(
            body.get("reasoning_effort").and_then(|v| v.as_str()),
            Some("minimal")
        );

        req.reasoning_effort = Some("   ".into());
        let (_url, _headers, body) = build_openai_request(&req, true);
        assert!(body.get("reasoning_effort").is_none());
    }

    #[test]
    fn anthropic_thinking_budget_y_max_tokens_ajustado() {
        let mut req = anthropic_request(Vec::new());
        // Sin esfuerzo no hay bloque `thinking` ni cambios en max_tokens.
        let (_url, _headers, body) = build_anthropic_request(&req, true);
        assert!(body.get("thinking").is_none());
        assert_eq!(body.get("max_tokens").and_then(|v| v.as_u64()), Some(4096));

        req.reasoning_effort = Some("high".into());
        let (_url, _headers, body) = build_anthropic_request(&req, true);
        assert_eq!(
            body.pointer("/thinking/type").and_then(|v| v.as_str()),
            Some("enabled")
        );
        assert_eq!(
            body.pointer("/thinking/budget_tokens")
                .and_then(|v| v.as_u64()),
            Some(4096)
        );
        assert_eq!(
            body.get("max_tokens").and_then(|v| v.as_u64()),
            Some(5120),
            "max_tokens debe superar al presupuesto de razonamiento"
        );

        // allow_reasoning=false omite el bloque y conserva max_tokens.
        let (_url, _headers, body) = build_anthropic_request(&req, false);
        assert!(body.get("thinking").is_none());
        assert_eq!(body.get("max_tokens").and_then(|v| v.as_u64()), Some(4096));

        // off / none desactiva el razonamiento.
        for effort in ["off", "none"] {
            req.reasoning_effort = Some(effort.into());
            let (_url, _headers, body) = build_anthropic_request(&req, true);
            assert!(body.get("thinking").is_none(), "{effort}");
            assert_eq!(
                body.get("max_tokens").and_then(|v| v.as_u64()),
                Some(4096),
                "{effort}"
            );
        }

        req.reasoning_effort = Some("max".into());
        let (_url, _headers, body) = build_anthropic_request(&req, true);
        assert_eq!(
            body.pointer("/thinking/budget_tokens")
                .and_then(|v| v.as_u64()),
            Some(8192)
        );
        assert_eq!(body.get("max_tokens").and_then(|v| v.as_u64()), Some(9216));

        req.reasoning_effort = Some("low".into());
        let (_url, _headers, body) = build_anthropic_request(&req, true);
        assert_eq!(
            body.pointer("/thinking/budget_tokens")
                .and_then(|v| v.as_u64()),
            Some(1024)
        );
        assert_eq!(body.get("max_tokens").and_then(|v| v.as_u64()), Some(4096));

        // El límite superior de salida se respeta (16384).
        req.max_tokens = 20_000;
        req.reasoning_effort = Some("medium".into());
        let (_url, _headers, body) = build_anthropic_request(&req, true);
        assert_eq!(
            body.pointer("/thinking/budget_tokens")
                .and_then(|v| v.as_u64()),
            Some(2048)
        );
        assert_eq!(
            body.get("max_tokens").and_then(|v| v.as_u64()),
            Some(16_384)
        );
    }

    fn test_attachment(
        kind: AttachmentKind,
        name: &str,
        mime: &str,
        data: &str,
    ) -> crate::agent::context::Attachment {
        crate::agent::context::Attachment {
            kind,
            name: name.into(),
            mime: mime.into(),
            data_base64: data.into(),
            size_bytes: data.len() as u64,
            path: None,
        }
    }

    #[test]
    fn openai_imagen_adjunta_usa_content_array_con_image_url() {
        let mut req = openai_request(Vec::new(), Vec::new());
        req.messages = vec![Message::user_with_attachments(
            "describe la imagen",
            vec![test_attachment(
                AttachmentKind::Image,
                "foto.png",
                "image/png",
                "iVBORw0KGgo=",
            )],
        )];
        let (_url, _headers, body) = build_openai_request(&req, true);
        let messages = body
            .get("messages")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        assert_eq!(
            messages[0].get("role").and_then(|v| v.as_str()),
            Some("system")
        );
        let user = &messages[1];
        assert_eq!(user.get("role").and_then(|v| v.as_str()), Some("user"));
        let parts = user
            .get("content")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        assert_eq!(parts.len(), 2);
        assert_eq!(
            parts[0],
            json!({"type": "text", "text": "describe la imagen"})
        );
        assert_eq!(
            parts[1].get("type").and_then(|v| v.as_str()),
            Some("image_url")
        );
        assert_eq!(
            parts[1].pointer("/image_url/url").and_then(|v| v.as_str()),
            Some("data:image/png;base64,iVBORw0KGgo=")
        );
    }

    #[test]
    fn openai_video_adjunto_usa_video_url_y_sin_texto_no_lo_incluye() {
        let mut req = openai_request(Vec::new(), Vec::new());
        req.messages = vec![Message::user_with_attachments(
            "   ",
            vec![test_attachment(
                AttachmentKind::Video,
                "clip.mp4",
                "video/mp4",
                "AAAA",
            )],
        )];
        let (_url, _headers, body) = build_openai_request(&req, true);
        let user = body.pointer("/messages/1").cloned().unwrap_or(Value::Null);
        let parts = user
            .get("content")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        assert_eq!(parts.len(), 1, "sin texto solo va el adjunto de vídeo");
        assert_eq!(
            parts[0].get("type").and_then(|v| v.as_str()),
            Some("video_url")
        );
        assert_eq!(
            parts[0].pointer("/video_url/url").and_then(|v| v.as_str()),
            Some("data:video/mp4;base64,AAAA")
        );
    }

    #[test]
    fn openai_mensaje_plano_sin_adjuntos_no_cambia() {
        let req = openai_request(Vec::new(), Vec::new());
        let (_url, _headers, body) = build_openai_request(&req, true);
        assert_eq!(body.pointer("/messages/1/content"), Some(&json!("hola")));
        assert_eq!(
            body.pointer("/messages/1/role").and_then(|v| v.as_str()),
            Some("user")
        );
    }

    #[test]
    fn anthropic_imagen_adjunta_usa_bloque_image_base64() {
        let mut req = anthropic_request(Vec::new());
        req.messages = vec![Message::user_with_attachments(
            "mira esto",
            vec![test_attachment(
                AttachmentKind::Image,
                "foto.png",
                "image/png",
                "iVBORw0KGgo=",
            )],
        )];
        let (_url, _headers, body) = build_anthropic_request(&req, true);
        let messages = body
            .get("messages")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        assert_eq!(messages.len(), 1);
        let blocks = messages[0]
            .get("content")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0], json!({"type": "text", "text": "mira esto"}));
        assert_eq!(
            blocks[1].get("type").and_then(|v| v.as_str()),
            Some("image")
        );
        assert_eq!(
            blocks[1].pointer("/source/type").and_then(|v| v.as_str()),
            Some("base64")
        );
        assert_eq!(
            blocks[1]
                .pointer("/source/media_type")
                .and_then(|v| v.as_str()),
            Some("image/png")
        );
        assert_eq!(
            blocks[1].pointer("/source/data").and_then(|v| v.as_str()),
            Some("iVBORw0KGgo=")
        );
    }

    #[test]
    fn anthropic_video_adjunto_se_omite_con_nota_si_no_hay_texto() {
        let mut req = anthropic_request(Vec::new());
        req.messages = vec![Message::user_with_attachments(
            "",
            vec![test_attachment(
                AttachmentKind::Video,
                "clip.mp4",
                "video/mp4",
                "AAAA",
            )],
        )];
        let (_url, _headers, body) = build_anthropic_request(&req, true);
        let messages = body
            .get("messages")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        assert_eq!(
            messages.len(),
            1,
            "el mensaje con solo vídeo no debe descartarse"
        );
        let blocks = messages[0]
            .get("content")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].get("type").and_then(|v| v.as_str()), Some("text"));
        let text = blocks[0].get("text").and_then(|v| v.as_str()).unwrap_or("");
        assert!(
            text.contains("[Vídeo adjunto no soportado por Anthropic: clip.mp4]"),
            "nota inesperada: {text}"
        );
        assert!(
            blocks
                .iter()
                .all(|b| b.get("type").and_then(|v| v.as_str()) != Some("image")),
            "no debe emitirse bloque image para vídeo"
        );
    }
}
