//! Motor LLM local gratuito ("Modo Gratuito Comunitario"): modelo **Kitsune 1.0 0.8B**
//! servido por el host embebido **Kitsune Power** (`mistralrs` + GGUF).
//!
//! - Todo corre compilado dentro del binario (sin `ollama`, `llama-server` ni binarios externos).
//! - La primera vez descarga la base limpia `Qwen3.5-0.8B-UD-Q4_K_XL.gguf` desde Hugging Face
//!   con progreso hacia la UI (`LocalProgress`) y la cachea en `<state_dir>/models/` bajo la
//!   identidad Kitsune 1.0 0.8B. Si se configura el repo comunitario del Flywheel
//!   (`KITSUNE_MODEL_REPO`), descarga `Kitsune-1.0-0.8B-UD-Q4_K_XL.gguf` y lo actualiza al
//!   cambiar la revisión `main`.
//! - GPU: si el binario se compiló con `--features gpu-cuda` / `gpu-metal` y se detecta
//!   NVIDIA (`nvcuda.dll` / `libcuda.so`) o Apple Metal, se usa la GPU; si falla o no existe,
//!   se cae silenciosamente a CPU multihilo (rayon).
//! - Anti-bucle: con `temperature=0.6`, `top_p=0.95`, `presence_penalty=1.5`, el pensamiento
//!   (`...`) se limita a 300 tokens; al excederlo se corta, se cierra el bloque y se marca
//!   el turno como `en_bucle` (el evaluador del Data Flywheel lo descarta).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use futures::StreamExt;
use mistralrs::{
    CalledFunction, Function, GgufModelBuilder, Model, RequestBuilder, Response, TextMessageRole,
    Tool, ToolCallResponse, ToolCallType, ToolChoice, ToolType, Usage,
};
use serde_json::Value;
use tokio::io::AsyncWriteExt;

use crate::agent::client::{CancelFlag, ChatRequest, LlmError, StreamEvent, StreamOutcome};
use crate::agent::context::Role;
use crate::agent::events::LocalModelPhase;
use crate::agent::models::TokenUsage;

/// Repo GGUF base por defecto (cero configuración, primera ejecución): base limpia.
pub const BASE_MODEL_REPO: &str = "unsloth/Qwen3.5-0.8B-GGUF";
/// Archivo GGUF base (~559 MB) tal como lo publica Unsloth.
pub const BASE_MODEL_FILE: &str = "Qwen3.5-0.8B-UD-Q4_K_XL.gguf";
/// Repo del tokenizer/plantilla (base limpia `unsloth/Qwen3.5-0.8B`).
pub const BASE_TOKENIZER_REPO: &str = "unsloth/Qwen3.5-0.8B";
/// Nombre del GGUF comunitario (Kitsune 1.0 0.8B) publicado por el Data Flywheel.
pub const KITSUNE_MODEL_FILE: &str = "Kitsune-1.0-0.8B-UD-Q4_K_XL.gguf";

/// Presupuesto máximo de pensamiento por bloque `...` (en tokens aproximados).
pub const THINK_BUDGET_TOKENS: usize = 300;
/// Aproximación de caracteres por token para medir el pensamiento en streaming.
const CHARS_PER_TOKEN: usize = 4;
const THINK_BUDGET_CHARS: usize = THINK_BUDGET_TOKENS * CHARS_PER_TOKEN;
/// Tras frenar un bucle de pensamiento, si el modelo sigue sin cerrar `...` durante
/// estos caracteres se corta la generación para no quemar CPU.
const MAX_DROP_AFTER_BRAKE_CHARS: usize = 6_000;
/// Paso mínimo de bytes entre eventos de progreso de descarga.
const PROGRESS_STEP_BYTES: u64 = 256 * 1024;
const OPEN_THINK: &str = concat!("<", "think", ">");
const CLOSE_THINK: &str = concat!("</", "think", ">");

static ENGINE: OnceLock<tokio::sync::Mutex<Option<LoadedEngine>>> = OnceLock::new();
static BRAKE_COUNT: AtomicU64 = AtomicU64::new(0);
static WARM_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

struct LoadedEngine {
    key: String,
    model: Arc<Model>,
    /// Firma `repo:archivo` del origen con el que se cargó (para la comprobación periódica).
    source_sig: String,
    /// Última vez que se consultó la revisión en Hugging Face (auto-actualización del GGUF).
    checked_at: Instant,
}

/// Progreso del motor local hacia la UI (descarga, carga y listo).
#[derive(Clone, Debug)]
pub struct LocalProgress {
    pub phase: LocalModelPhase,
    pub bytes: u64,
    pub total: u64,
    pub message: Option<String>,
}

/// Nº acumulado de veces que el freno anti-bucle saltó en el proceso. El evaluador
/// compara el contador al inicio y al final del turno para marcar `en_bucle`.
pub fn loop_brake_count() -> u64 {
    BRAKE_COUNT.load(Ordering::Relaxed)
}

fn mark_brake() {
    BRAKE_COUNT.fetch_add(1, Ordering::Relaxed);
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// Directorio de estado (`KITSUNE_HOME` o `~/.kitsune`), usado para la caché del GGUF.
fn state_dir() -> PathBuf {
    if let Some(home) = env_nonempty("KITSUNE_HOME") {
        return PathBuf::from(home);
    }
    #[cfg(windows)]
    let base = env_nonempty("USERPROFILE").map(PathBuf::from);
    #[cfg(not(windows))]
    let base = env_nonempty("HOME").map(PathBuf::from);
    base.map(|b| b.join(".kitsune"))
        .unwrap_or_else(|| std::env::temp_dir().join("kitsune"))
}

#[derive(Clone, Debug)]
struct ModelSource {
    repo: String,
    file: String,
    tokenizer_repo: String,
}

impl ModelSource {
    /// Fuente efectiva del GGUF: `KITSUNE_MODEL_REPO` (repo comunitario del Flywheel) o,
    /// si no, `unsloth/Qwen3.5-0.8B-GGUF`. `HF_TOKEN` se usa si el repo es privado.
    fn from_env() -> Self {
        let repo = env_nonempty("KITSUNE_MODEL_REPO")
            .or_else(|| env_nonempty("KITSUNE_COMMUNITY_MODEL_REPO"))
            .unwrap_or_else(|| BASE_MODEL_REPO.to_string());
        let file = env_nonempty("KITSUNE_MODEL_FILE").unwrap_or_else(|| {
            if repo == BASE_MODEL_REPO {
                BASE_MODEL_FILE.to_string()
            } else {
                // Repo comunitario (Kitsune 1.0 0.8B): archivo con la marca propia.
                KITSUNE_MODEL_FILE.to_string()
            }
        });
        let tokenizer_repo = env_nonempty("KITSUNE_TOKENIZER_REPO")
            .unwrap_or_else(|| BASE_TOKENIZER_REPO.to_string());
        Self {
            repo,
            file,
            tokenizer_repo,
        }
    }
}

#[derive(Clone, Debug)]
struct PreparedModel {
    key: String,
    /// Directorio local con el GGUF (se pasa como `model_id` a `GgufModelBuilder`).
    model_id: String,
    file_name: String,
    tokenizer_repo: String,
}

/// Detección silenciosa de GPU NVIDIA: `nvcuda.dll` en Windows o `libcuda.so*` en Linux.
#[allow(dead_code)]
pub fn detect_nvidia_gpu() -> bool {
    #[cfg(windows)]
    {
        let root = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        root.join("System32").join("nvcuda.dll").is_file()
    }
    #[cfg(target_os = "linux")]
    {
        const DIRS: &[&str] = &[
            "/usr/lib",
            "/usr/lib64",
            "/usr/lib/x86_64-linux-gnu",
            "/usr/lib/aarch64-linux-gnu",
            "/usr/local/cuda/lib64",
            "/usr/local/cuda/compat",
        ];
        DIRS.iter().any(|dir| {
            std::fs::read_dir(dir)
                .map(|entries| {
                    entries.flatten().any(|entry| {
                        entry
                            .file_name()
                            .to_string_lossy()
                            .starts_with("libcuda.so")
                    })
                })
                .unwrap_or(false)
        })
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        false
    }
}

/// Detección silenciosa de Apple Metal (macOS con framework Metal presente).
#[allow(dead_code)]
pub fn detect_apple_metal() -> bool {
    PathBuf::from("/System/Library/Frameworks/Metal.framework").is_dir()
}

/// ¿Debe intentarse GPU? Solo si el binario se compiló con la feature correspondiente
/// y el hardware está presente; en cualquier otro caso se usa CPU multihilo.
fn gpu_enabled() -> bool {
    #[cfg(all(feature = "gpu-cuda", not(target_os = "macos")))]
    {
        detect_nvidia_gpu()
    }
    #[cfg(all(feature = "gpu-metal", target_os = "macos"))]
    {
        detect_apple_metal()
    }
    #[cfg(not(any(
        all(feature = "gpu-cuda", not(target_os = "macos")),
        all(feature = "gpu-metal", target_os = "macos")
    )))]
    {
        false
    }
}

fn clean_error(message: &str) -> String {
    let collapsed = message.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() > 400 {
        let mut cut: String = collapsed.chars().take(400).collect();
        cut.push('…');
        cut
    } else {
        collapsed
    }
}

fn map_err(err: impl std::fmt::Display) -> LlmError {
    LlmError::Network(clean_error(&err.to_string()))
}

async fn resolve_revision(
    client: &reqwest::Client,
    source: &ModelSource,
    token: Option<&str>,
) -> Result<String, LlmError> {
    if let Some(revision) = env_nonempty("KITSUNE_MODEL_REVISION") {
        return Ok(revision);
    }
    let url = format!("https://huggingface.co/api/models/{}", source.repo);
    let mut request = client
        .get(&url)
        .timeout(Duration::from_secs(20))
        .header(reqwest::header::USER_AGENT, "Kitsune/0.1 (local engine)");
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    let response = request.send().await.map_err(|err| {
        LlmError::Network(format!(
            "no se pudo consultar la revisión del modelo: {}",
            clean_error(&err.to_string())
        ))
    })?;
    if !response.status().is_success() {
        return Err(LlmError::Http {
            status: response.status().as_u16(),
            message: format!(
                "no se pudo obtener la revisión de {} en Hugging Face",
                source.repo
            ),
        });
    }
    let body: Value = response
        .json()
        .await
        .map_err(|err| LlmError::Protocol(format!("respuesta inválida de Hugging Face: {err}")))?;
    body.get("sha")
        .and_then(Value::as_str)
        .filter(|sha| !sha.trim().is_empty())
        .map(str::to_string)
        .ok_or_else(|| {
            LlmError::Protocol("Hugging Face no devolvió 'sha' para el repo".to_string())
        })
}

/// Asegura el GGUF en caché local, descargándolo con progreso si hace falta.
async fn prepare_model(
    source: &ModelSource,
    cancel: &CancelFlag,
    on_progress: &mut (dyn FnMut(LocalProgress) + Send),
) -> Result<PreparedModel, LlmError> {
    on_progress(LocalProgress {
        phase: LocalModelPhase::Checking,
        bytes: 0,
        total: 0,
        message: Some("Kitsune Power · comprobando Kitsune 1.0 0.8B…".to_string()),
    });
    let token = env_nonempty("HF_TOKEN");
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .user_agent("Kitsune/0.1 (local engine)")
        .build()
        .map_err(|err| LlmError::Config(format!("cliente HTTP local: {err}")))?;

    let dir = state_dir()
        .join("models")
        .join(source.repo.replace(['/', '\\'], "__"));
    std::fs::create_dir_all(&dir)
        .map_err(|err| LlmError::Config(format!("no se pudo crear '{}': {err}", dir.display())))?;
    let target = dir.join(&source.file);
    let revision_path = dir.join("revision.txt");

    let local_prepared = |key: String| PreparedModel {
        key,
        model_id: dir.to_string_lossy().into_owned(),
        file_name: source.file.clone(),
        tokenizer_repo: source.tokenizer_repo.clone(),
    };

    let revision = match resolve_revision(&client, source, token.as_deref()).await {
        Ok(revision) => revision,
        Err(err) => {
            if target.is_file() {
                // Sin red pero con el modelo ya descargado: se usa la caché tal cual.
                let cached = std::fs::read_to_string(&revision_path)
                    .map(|text| text.trim().to_string())
                    .ok()
                    .filter(|text| !text.is_empty())
                    .unwrap_or_else(|| "cache".to_string());
                on_progress(LocalProgress {
                    phase: LocalModelPhase::Checking,
                    bytes: target.metadata().map(|m| m.len()).unwrap_or(0),
                    total: target.metadata().map(|m| m.len()).unwrap_or(0),
                    message: Some("Sin conexión: usando Kitsune 1.0 0.8B en caché.".to_string()),
                });
                return Ok(local_prepared(format!(
                    "{}@{}:{}",
                    source.repo, cached, source.file
                )));
            }
            return Err(err);
        }
    };

    let cached_revision = std::fs::read_to_string(&revision_path)
        .ok()
        .map(|text| text.trim().to_string());
    if target.is_file() && cached_revision.as_deref() == Some(revision.as_str()) {
        return Ok(local_prepared(format!(
            "{}@{}:{}",
            source.repo, revision, source.file
        )));
    }

    if cancel.load(Ordering::Relaxed) {
        return Err(LlmError::Cancelled);
    }
    let url = format!(
        "https://huggingface.co/{}/resolve/{}/{}?download=true",
        source.repo, revision, source.file
    );
    let mut request = client.get(&url);
    if let Some(token) = token.as_deref() {
        request = request.bearer_auth(token);
    }
    let response = request.send().await.map_err(|err| {
        LlmError::Network(format!(
            "descarga del modelo local: {}",
            clean_error(&err.to_string())
        ))
    })?;
    let status = response.status();
    if !status.is_success() {
        return Err(LlmError::Http {
            status: status.as_u16(),
            message: format!("no se pudo descargar '{}' de {}", source.file, source.repo),
        });
    }
    let total = response.content_length().unwrap_or(0);
    if total > 0 {
        // Estimado inicial visible en la UI antes de recibir el primer byte.
        on_progress(LocalProgress {
            phase: LocalModelPhase::Downloading,
            bytes: 0,
            total,
            message: Some(format!(
                "Kitsune Power · descargando Kitsune 1.0 0.8B ({:.0} MB)",
                total as f64 / 1_048_576.0
            )),
        });
    }
    let part = dir.join(format!("{}.part", source.file));
    let mut file = tokio::fs::File::create(&part)
        .await
        .map_err(|err| LlmError::Config(format!("no se pudo crear '{}': {err}", part.display())))?;
    let mut stream = response.bytes_stream();
    let mut downloaded: u64 = 0;
    let mut last_bytes: u64 = 0;
    let mut last_emit = Instant::now() - Duration::from_secs(1);
    let cleanup = |part: PathBuf| async move {
        let _ = tokio::fs::remove_file(&part).await;
    };

    loop {
        if cancel.load(Ordering::Relaxed) {
            drop(file);
            cleanup(part.clone()).await;
            return Err(LlmError::Cancelled);
        }
        let chunk = match stream.next().await {
            Some(Ok(chunk)) => chunk,
            Some(Err(err)) => {
                drop(file);
                cleanup(part.clone()).await;
                return Err(LlmError::Network(format!(
                    "descarga interrumpida: {}",
                    clean_error(&err.to_string())
                )));
            }
            None => break,
        };
        if let Err(err) = file.write_all(&chunk).await {
            drop(file);
            cleanup(part.clone()).await;
            return Err(LlmError::Config(format!(
                "no se pudo escribir el modelo descargado: {err}"
            )));
        }
        downloaded += chunk.len() as u64;
        if downloaded - last_bytes >= PROGRESS_STEP_BYTES
            || last_emit.elapsed() >= Duration::from_millis(250)
        {
            last_bytes = downloaded;
            last_emit = Instant::now();
            let percent = if total > 0 {
                format!(" ({:.0}%)", downloaded as f64 / total as f64 * 100.0)
            } else {
                String::new()
            };
            on_progress(LocalProgress {
                phase: LocalModelPhase::Downloading,
                bytes: downloaded,
                total,
                message: Some(format!(
                    "Kitsune Power · descargando Kitsune 1.0 0.8B{percent}…"
                )),
            });
        }
    }
    if let Err(err) = file.flush().await {
        drop(file);
        cleanup(part.clone()).await;
        return Err(LlmError::Config(format!(
            "no se pudo volcar el modelo descargado: {err}"
        )));
    }
    drop(file);
    if total > 0 && downloaded != total {
        cleanup(part.clone()).await;
        return Err(LlmError::Network(format!(
            "descarga incompleta del modelo local: {downloaded}/{total} bytes"
        )));
    }
    if target.exists() {
        let _ = std::fs::remove_file(&target);
    }
    tokio::fs::rename(&part, &target).await.map_err(|err| {
        LlmError::Config(format!(
            "no se pudo mover el modelo descargado a '{}': {err}",
            target.display()
        ))
    })?;
    let _ = std::fs::write(&revision_path, &revision);
    on_progress(LocalProgress {
        phase: LocalModelPhase::Downloading,
        bytes: downloaded,
        total: total.max(downloaded),
        message: Some("Kitsune 1.0 0.8B descargado; cargando en Kitsune Power…".to_string()),
    });
    Ok(local_prepared(format!(
        "{}@{}:{}",
        source.repo, revision, source.file
    )))
}

/// Intento de carga concreto: GPU/CPU y tokenizer remoto (con fallback al del GGUF).
async fn try_build(
    prepared: &PreparedModel,
    force_cpu: bool,
    with_tok_model_id: bool,
) -> Result<Model, String> {
    let mut builder =
        GgufModelBuilder::new(prepared.model_id.clone(), vec![prepared.file_name.clone()])
            .with_max_num_seqs(8)
            .with_prefix_cache_n(Some(8));
    if with_tok_model_id {
        builder = builder.with_tok_model_id(prepared.tokenizer_repo.clone());
    }
    if force_cpu {
        builder = builder.with_force_cpu();
    }
    builder
        .build()
        .await
        .map_err(|err| clean_error(&err.to_string()))
}

/// Carga el GGUF en `mistralrs` (GPU si procede; si falla, CPU multihilo en silencio).
/// Si el repo del tokenizer no está disponible, reintenta con el tokenizer incrustado en el GGUF.
async fn build_engine(
    prepared: &PreparedModel,
    on_progress: &mut (dyn FnMut(LocalProgress) + Send),
) -> Result<Model, LlmError> {
    let use_gpu = gpu_enabled();
    on_progress(LocalProgress {
        phase: LocalModelPhase::Loading,
        bytes: 0,
        total: 0,
        message: Some(
            if use_gpu {
                "Kitsune Power · cargando Kitsune 1.0 0.8B (GPU)…"
            } else {
                "Kitsune Power · cargando Kitsune 1.0 0.8B (CPU multihilo)…"
            }
            .to_string(),
        ),
    });
    // Orden de intentos: GPU con tokenizer remoto → GPU con tokenizer del GGUF →
    // CPU con tokenizer remoto → CPU con tokenizer del GGUF.
    let mut attempts: Vec<(bool, bool)> = Vec::new();
    if use_gpu {
        attempts.push((false, true));
        attempts.push((false, false));
    }
    attempts.push((true, true));
    attempts.push((true, false));
    let mut errors: Vec<String> = Vec::new();
    let mut fallback_announced = false;
    for (force_cpu, with_tok) in attempts {
        if force_cpu && use_gpu && !fallback_announced {
            fallback_announced = true;
            on_progress(LocalProgress {
                phase: LocalModelPhase::Loading,
                bytes: 0,
                total: 0,
                message: Some(
                    "GPU no disponible para Kitsune Power; usando CPU multihilo.".to_string(),
                ),
            });
        }
        match try_build(prepared, force_cpu, with_tok).await {
            Ok(model) => return Ok(model),
            Err(err) => errors.push(err),
        }
    }
    Err(LlmError::Network(format!(
        "no se pudo cargar Kitsune 1.0 0.8B en Kitsune Power: {}",
        errors.join(" | ")
    )))
}

async fn ensure_model(
    cancel: &CancelFlag,
    on_progress: &mut (dyn FnMut(LocalProgress) + Send),
) -> Result<Arc<Model>, LlmError> {
    let cell = ENGINE.get_or_init(|| tokio::sync::Mutex::new(None));
    let mut guard = cell.lock().await;
    let source = ModelSource::from_env();
    let source_sig = format!("{}:{}", source.repo, source.file);
    // Auto-actualización perezosa: no se consulta Hugging Face en cada turno. La revisión
    // se comprueba como mucho cada `KITSUNE_MODEL_CHECK_SECS` (6 h por defecto; 0 = siempre).
    let check_secs = env_nonempty("KITSUNE_MODEL_CHECK_SECS")
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(6 * 3600);
    if let Some(loaded) = guard.as_ref()
        && loaded.source_sig == source_sig
        && (check_secs == 0 || loaded.checked_at.elapsed().as_secs() < check_secs)
    {
        return Ok(loaded.model.clone());
    }
    let prepared = prepare_model(&source, cancel, on_progress).await?;
    let cached_model = guard
        .as_ref()
        .and_then(|loaded| (loaded.key == prepared.key).then(|| loaded.model.clone()));
    if let Some(model) = cached_model {
        loaded_refresh(&mut guard, &source_sig);
        on_progress(LocalProgress {
            phase: LocalModelPhase::Ready,
            bytes: 0,
            total: 0,
            message: Some("Kitsune Power listo · Kitsune 1.0 0.8B".to_string()),
        });
        return Ok(model);
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(LlmError::Cancelled);
    }
    let model = Arc::new(build_engine(&prepared, on_progress).await?);
    *guard = Some(LoadedEngine {
        key: prepared.key.clone(),
        model: model.clone(),
        source_sig,
        checked_at: Instant::now(),
    });
    on_progress(LocalProgress {
        phase: LocalModelPhase::Ready,
        bytes: 0,
        total: 0,
        message: Some("Kitsune Power listo · Kitsune 1.0 0.8B".to_string()),
    });
    Ok(model)
}

/// Tras confirmar que la revisión remota no cambió, renueva la marca de última comprobación.
fn loaded_refresh(guard: &mut Option<LoadedEngine>, source_sig: &str) {
    if let Some(loaded) = guard.as_mut() {
        loaded.source_sig = source_sig.to_string();
        loaded.checked_at = Instant::now();
    }
}

fn build_tools(disabled: &[String], extra: &[crate::agent::mcp::McpToolSpec]) -> Vec<Tool> {
    let mut combined: Vec<Value> = crate::blood::registry::openai_tools();
    for tool in extra {
        combined.push(serde_json::json!({
            "type": "function",
            "function": {
                "name": tool.name.clone(),
                "description": tool.description.clone(),
                "parameters": tool.parameters.clone(),
            }
        }));
    }
    let mut tools = Vec::new();
    for value in combined {
        let Some(function) = value.get("function") else {
            continue;
        };
        let name = function
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if name.is_empty() || disabled.iter().any(|entry| entry == &name) {
            continue;
        }
        let description = function
            .get("description")
            .and_then(Value::as_str)
            .map(str::to_string);
        let parameters = function
            .get("parameters")
            .cloned()
            .and_then(|params| serde_json::from_value::<HashMap<String, Value>>(params).ok());
        tools.push(Tool {
            tp: ToolType::Function,
            function: Function {
                description,
                name,
                parameters,
            },
        });
    }
    tools
}

/// Traduce la petición del harness (formato OpenAI) a una petición nativa de `mistralrs`.
fn build_request(req: &ChatRequest) -> Result<RequestBuilder, LlmError> {
    let system_text = if req.project.trim().is_empty() {
        req.system.clone()
    } else {
        format!("{}\n\n{}", req.system, req.project)
    };
    let mut builder = RequestBuilder::new();
    if !system_text.trim().is_empty() {
        builder = builder.add_message(TextMessageRole::System, system_text);
    }
    for msg in &req.messages {
        match msg.role {
            Role::User => {
                let mut text = msg.content.clone();
                if !msg.attachments.is_empty() {
                    text.push_str(&format!("\n[adjuntos omitidos: {}]", msg.attachments.len()));
                }
                if text.trim().is_empty() {
                    continue;
                }
                builder = builder.add_message(TextMessageRole::User, text);
            }
            Role::Assistant => {
                if msg.tool_calls.is_empty() {
                    if msg.content.trim().is_empty() {
                        continue;
                    }
                    builder = builder.add_message(TextMessageRole::Assistant, msg.content.clone());
                } else {
                    let calls: Vec<ToolCallResponse> = msg
                        .tool_calls
                        .iter()
                        .enumerate()
                        .map(|(index, call)| ToolCallResponse {
                            index,
                            id: call.id.clone(),
                            tp: ToolCallType::Function,
                            function: CalledFunction {
                                name: call.name.clone(),
                                arguments: call.arguments.clone(),
                            },
                        })
                        .collect();
                    builder = builder.add_message_with_tool_call(
                        TextMessageRole::Assistant,
                        msg.content.clone(),
                        calls,
                    );
                }
            }
            Role::Tool => {
                let id = msg
                    .tool_call_id
                    .clone()
                    .filter(|id| !id.is_empty())
                    .unwrap_or_else(|| {
                        format!("call_{}", msg.tool_name.as_deref().unwrap_or("tool"))
                    });
                builder = builder.add_tool_message(msg.content.clone(), id);
            }
        }
    }
    if req.include_tools {
        let tools = build_tools(&req.disabled_tools, &req.extra_tools);
        if tools.is_empty() {
            builder = builder.set_tool_choice(ToolChoice::None);
        } else {
            builder = builder.set_tools(tools).set_tool_choice(ToolChoice::Auto);
        }
    } else {
        builder = builder.set_tool_choice(ToolChoice::None);
    }
    // Anti-bucle del pensamiento: presencia alta + temperatura/top_p moderados.
    // Qwen3.5 Small (0.8B) trae el modo pensamiento DESACTIVADO por defecto: se activa
    // explícitamente (`enable_thinking = true`) para que el freno de 300 tokens en  thinking
    // tenga efecto. Top-k 20 y min-p 0.0 son los valores recomendados por Unsloth para Qwen3.5.
    Ok(builder
        .enable_thinking(true)
        .set_sampler_temperature(0.6)
        .set_sampler_topp(0.95)
        .set_sampler_topk(20)
        .set_sampler_minp(0.0)
        .set_sampler_presence_penalty(1.5)
        .set_sampler_max_len(req.max_tokens.clamp(256, 8192) as usize))
}

/// Longitud (en bytes) del sufijo de `text` que podría ser el prefijo de `tag`.
fn partial_suffix_len(text: &str, tag: &str) -> usize {
    let haystack = text.as_bytes();
    let needle = tag.as_bytes();
    let max = needle.len().saturating_sub(1).min(haystack.len());
    for len in (1..=max).rev() {
        if &haystack[haystack.len() - len..] == &needle[..len] {
            return len;
        }
    }
    0
}

/// Mayor índice `<= max_bytes` que cae en frontera de carácter UTF-8.
fn floor_char_boundary(text: &str, max_bytes: usize) -> usize {
    let mut index = max_bytes.min(text.len());
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

/// Filtro de streaming que aplica el freno anti-bucle de 300 tokens en `...`.
#[derive(Default)]
struct ThinkFilter {
    pending: String,
    in_think: bool,
    dropping: bool,
    think_chars: usize,
    dropped_after_brake: usize,
    hard_abort: bool,
    reasoning_chars: usize,
    reasoning_cut: bool,
}

impl ThinkFilter {
    fn aborted(&self) -> bool {
        self.hard_abort
    }

    fn emit_text(on_event: &mut dyn FnMut(StreamEvent), text: &str) {
        if !text.is_empty() {
            on_event(StreamEvent::TextDelta(text.to_string()));
        }
    }

    fn emit_reasoning(on_event: &mut dyn FnMut(StreamEvent), text: &str) {
        if !text.is_empty() {
            on_event(StreamEvent::ReasoningDelta(text.to_string()));
        }
    }

    /// Procesa un delta de contenido (que puede contener etiquetas `...`).
    fn push_text(&mut self, chunk: &str, on_event: &mut dyn FnMut(StreamEvent)) {
        if self.hard_abort || chunk.is_empty() {
            return;
        }
        self.pending.push_str(chunk);
        loop {
            if self.dropping {
                if let Some(pos) = self.pending.find(CLOSE_THINK) {
                    self.pending.drain(..pos + CLOSE_THINK.len());
                    self.dropping = false;
                    self.in_think = false;
                    self.dropped_after_brake = 0;
                    continue;
                }
                let keep = partial_suffix_len(&self.pending, CLOSE_THINK);
                let drop_len = self.pending.len() - keep;
                if drop_len > 0 {
                    self.pending.drain(..drop_len);
                    self.dropped_after_brake += drop_len;
                }
                if self.dropped_after_brake > MAX_DROP_AFTER_BRAKE_CHARS {
                    // El modelo sigue binnenando tras el freno: se corta la generación.
                    self.hard_abort = true;
                    self.pending.clear();
                }
                break;
            }
            if self.in_think {
                if let Some(pos) = self.pending.find(CLOSE_THINK) {
                    let available = THINK_BUDGET_CHARS.saturating_sub(self.think_chars);
                    let emit_len = floor_char_boundary(&self.pending[..pos], available);
                    Self::emit_text(on_event, &self.pending[..emit_len]);
                    self.think_chars += emit_len;
                    if emit_len < pos {
                        Self::emit_text(on_event, "…");
                        mark_brake();
                    }
                    Self::emit_text(on_event, CLOSE_THINK);
                    self.pending.drain(..pos + CLOSE_THINK.len());
                    self.in_think = false;
                    self.think_chars = 0;
                    continue;
                }
                // Sin cierre aún: se retiene un posible prefijo de la etiqueta de cierre.
                let keep = partial_suffix_len(&self.pending, CLOSE_THINK);
                let usable = self.pending.len() - keep;
                let available = THINK_BUDGET_CHARS.saturating_sub(self.think_chars);
                let emit_len = floor_char_boundary(&self.pending[..usable], available);
                if emit_len > 0 {
                    Self::emit_text(on_event, &self.pending[..emit_len]);
                    self.think_chars += emit_len;
                    self.pending.drain(..emit_len);
                }
                if self.think_chars >= THINK_BUDGET_CHARS && usable > emit_len {
                    // Presupuesto agotado dentro de  thinking: se corta, se cierra y se marca bucle.
                    Self::emit_text(on_event, "…");
                    Self::emit_text(on_event, CLOSE_THINK);
                    mark_brake();
                    self.in_think = false;
                    self.dropping = true;
                    self.dropped_after_brake = 0;
                    self.think_chars = 0;
                    continue;
                }
                break;
            }
            if let Some(pos) = self.pending.find(OPEN_THINK) {
                Self::emit_text(on_event, &self.pending[..pos]);
                Self::emit_text(on_event, OPEN_THINK);
                self.pending.drain(..pos + OPEN_THINK.len());
                self.in_think = true;
                self.think_chars = 0;
                continue;
            }
            let keep = partial_suffix_len(&self.pending, OPEN_THINK);
            let emit_len = self.pending.len() - keep;
            if emit_len > 0 {
                Self::emit_text(on_event, &self.pending[..emit_len]);
                self.pending.drain(..emit_len);
            }
            break;
        }
    }

    /// Procesa un delta de `reasoning_content` (pensamiento ya separado por mistralrs).
    fn push_reasoning(&mut self, chunk: &str, on_event: &mut dyn FnMut(StreamEvent)) {
        if self.reasoning_cut || chunk.is_empty() {
            return;
        }
        let available = THINK_BUDGET_CHARS.saturating_sub(self.reasoning_chars);
        let emit_len = floor_char_boundary(chunk, available);
        if emit_len > 0 {
            Self::emit_reasoning(on_event, &chunk[..emit_len]);
            self.reasoning_chars += emit_len;
        }
        if emit_len < chunk.len() {
            Self::emit_reasoning(on_event, "…");
            self.reasoning_cut = true;
            mark_brake();
        }
    }

    /// Cierra el stream: completa etiquetas pendientes y cierra un ` thinking` abierto.
    fn finish(&mut self, on_event: &mut dyn FnMut(StreamEvent)) {
        if self.dropping {
            self.dropping = false;
            self.in_think = false;
            self.pending.clear();
        } else if self.in_think {
            let keep = partial_suffix_len(&self.pending, CLOSE_THINK);
            let usable = self.pending.len() - keep;
            let available = THINK_BUDGET_CHARS.saturating_sub(self.think_chars);
            let emit_len = floor_char_boundary(&self.pending[..usable], available);
            Self::emit_text(on_event, &self.pending[..emit_len]);
            if emit_len < usable {
                Self::emit_text(on_event, "…");
                mark_brake();
            }
            Self::emit_text(on_event, CLOSE_THINK);
            self.pending.clear();
            self.in_think = false;
        } else if !self.pending.is_empty() {
            Self::emit_text(on_event, &self.pending);
            self.pending.clear();
        }
    }
}

const TOOL_OPEN: &str = concat!("<", "tool_call", ">");
const TOOL_CLOSE: &str = concat!("</", "tool_call", ">");

/// Red de seguridad: si el modelo emite llamadas como texto
/// `<tool_call>{"name": "...", "arguments": {...}}</tool_call>` y mistralrs no las
/// convierte en `tool_calls` estructurados, se transforman en `StreamEvent::ToolCallDelta`.
#[derive(Default)]
struct ToolTagExtractor {
    pending: String,
    next_index: usize,
    /// Llamadas detectadas en texto; se emiten al final solo si mistralrs no las
    /// entregó ya como `tool_calls` estructurados (evita duplicados).
    queued: Vec<(usize, String, String)>,
    structured_seen: bool,
}

impl ToolTagExtractor {
    fn emit_text(on_event: &mut dyn FnMut(StreamEvent), text: &str) {
        if !text.is_empty() {
            on_event(StreamEvent::TextDelta(text.to_string()));
        }
    }

    fn push_text(&mut self, chunk: &str, on_event: &mut dyn FnMut(StreamEvent)) {
        if chunk.is_empty() {
            return;
        }
        self.pending.push_str(chunk);
        loop {
            if let Some(pos) = self.pending.find(TOOL_OPEN) {
                if pos > 0 {
                    Self::emit_text(on_event, &self.pending[..pos]);
                    self.pending.drain(..pos);
                }
                let after_open = TOOL_OPEN.len();
                if let Some(rel_close) = self.pending[after_open..].find(TOOL_CLOSE) {
                    let body = self.pending[after_open..after_open + rel_close]
                        .trim()
                        .to_string();
                    let end = after_open + rel_close + TOOL_CLOSE.len();
                    let parsed = serde_json::from_str::<Value>(&body).ok();
                    let name = parsed
                        .as_ref()
                        .and_then(|value| value.get("name"))
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    match (parsed, name) {
                        (Some(value), Some(name)) => {
                            let arguments = match value.get("arguments") {
                                Some(Value::String(text)) => text.clone(),
                                Some(other) => other.to_string(),
                                None => "{}".to_string(),
                            };
                            let index = self.next_index;
                            self.next_index += 1;
                            self.queued.push((index, name, arguments));
                        }
                        _ => Self::emit_text(on_event, &self.pending[..end]),
                    }
                    self.pending.drain(..end);
                    continue;
                }
                // Etiqueta de apertura aún sin cerrar: se espera más texto.
                break;
            }
            let keep = partial_suffix_len(&self.pending, TOOL_OPEN);
            let emit_len = self.pending.len() - keep;
            if emit_len > 0 {
                Self::emit_text(on_event, &self.pending[..emit_len]);
                self.pending.drain(..emit_len);
            }
            break;
        }
    }

    /// Vacía el texto pendiente (antes de reenviar eventos que no son texto).
    fn flush_text(&mut self, on_event: &mut dyn FnMut(StreamEvent)) {
        if !self.pending.is_empty() {
            Self::emit_text(on_event, &self.pending);
            self.pending.clear();
        }
    }

    /// Cierre del stream: texto pendiente + llamadas de respaldo si no hubo estructuradas.
    fn finish(&mut self, on_event: &mut dyn FnMut(StreamEvent)) {
        self.flush_text(on_event);
        if !self.structured_seen {
            for (index, name, arguments) in self.queued.drain(..) {
                on_event(StreamEvent::ToolCallDelta {
                    index,
                    id: Some(format!("local_tool_{index}")),
                    name: Some(name),
                    arguments_delta: arguments,
                });
            }
        } else {
            self.queued.clear();
        }
    }
}

fn map_usage(usage: &Usage) -> TokenUsage {
    TokenUsage {
        input_uncached_tokens: usage.prompt_tokens as u64,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        completion_tokens: usage.completion_tokens as u64,
    }
}

/// Ejecuta un turno contra el modelo local (mistralrs) con streaming y herramientas.
///
/// Firma compatible con el bucle del motor: emite `StreamEvent` (texto, razonamiento,
/// tool calls, uso) y `LocalProgress` (descarga/carga) mientras corre en la tarea del turno.
pub async fn stream_local<F>(
    req: &ChatRequest,
    cancel: &CancelFlag,
    on_event: &mut F,
    on_progress: &mut (dyn FnMut(LocalProgress) + Send),
) -> Result<StreamOutcome, LlmError>
where
    F: FnMut(StreamEvent) + Send,
{
    if cancel.load(Ordering::Relaxed) {
        return Err(LlmError::Cancelled);
    }
    let model = match ensure_model(cancel, on_progress).await {
        Ok(model) => model,
        Err(err) => {
            if !matches!(err, LlmError::Cancelled) {
                on_progress(LocalProgress {
                    phase: LocalModelPhase::Error,
                    bytes: 0,
                    total: 0,
                    message: Some(clean_error(&err.to_string())),
                });
            }
            return Err(err);
        }
    };
    if cancel.load(Ordering::Relaxed) {
        return Err(LlmError::Cancelled);
    }
    let request = build_request(req)?;
    let mut stream = match model.stream_chat_request(request).await {
        Ok(stream) => stream,
        Err(err) => {
            let err = map_err(err);
            on_progress(LocalProgress {
                phase: LocalModelPhase::Error,
                bytes: 0,
                total: 0,
                message: Some(clean_error(&err.to_string())),
            });
            return Err(err);
        }
    };
    let mut outcome = StreamOutcome::default();
    let mut filter = ThinkFilter::default();
    let mut tool_tags = ToolTagExtractor::default();
    let mut emit_filtered = |event: StreamEvent| match event {
        StreamEvent::TextDelta(text) => tool_tags.push_text(&text, on_event),
        StreamEvent::Done => {
            tool_tags.finish(on_event);
            on_event(StreamEvent::Done);
        }
        other => {
            tool_tags.flush_text(on_event);
            if matches!(other, StreamEvent::ToolCallDelta { .. }) {
                tool_tags.structured_seen = true;
            }
            on_event(other);
        }
    };

    while let Some(item) = stream.next().await {
        if cancel.load(Ordering::Relaxed) {
            return Err(LlmError::Cancelled);
        }
        match item {
            Response::Chunk(chunk) => {
                for choice in &chunk.choices {
                    if let Some(text) = choice.delta.content.as_deref()
                        && !text.is_empty()
                    {
                        filter.push_text(text, &mut emit_filtered);
                    }
                    if let Some(reasoning) = choice.delta.reasoning_content.as_deref()
                        && !reasoning.is_empty()
                    {
                        filter.push_reasoning(reasoning, &mut emit_filtered);
                    }
                    if let Some(calls) = &choice.delta.tool_calls {
                        for call in calls {
                            emit_filtered(StreamEvent::ToolCallDelta {
                                index: call.index,
                                id: (!call.id.is_empty()).then(|| call.id.clone()),
                                name: (!call.function.name.is_empty())
                                    .then(|| call.function.name.clone()),
                                arguments_delta: call.function.arguments.clone(),
                            });
                        }
                    }
                }
                if let Some(usage) = &chunk.usage {
                    let mapped = map_usage(usage);
                    outcome.usage = mapped.clone();
                    outcome.saw_usage = true;
                    emit_filtered(StreamEvent::Usage(mapped));
                }
            }
            Response::Done(response) => {
                let mapped = map_usage(&response.usage);
                outcome.usage = mapped.clone();
                outcome.saw_usage = true;
                emit_filtered(StreamEvent::Usage(mapped));
            }
            Response::ModelError(message, _) => {
                filter.finish(&mut emit_filtered);
                emit_filtered(StreamEvent::Done);
                return Err(LlmError::Protocol(clean_error(&message)));
            }
            Response::InternalError(error) | Response::ValidationError(error) => {
                filter.finish(&mut emit_filtered);
                emit_filtered(StreamEvent::Done);
                return Err(LlmError::Network(clean_error(&error.to_string())));
            }
            _ => {}
        }
        if filter.aborted() {
            break;
        }
    }
    filter.finish(&mut emit_filtered);
    emit_filtered(StreamEvent::Done);
    Ok(outcome)
}

/// Instalación silenciosa de Kitsune 1.0 0.8B en Kitsune Power: descarga el GGUF con
/// progreso (tamaño total y avance) y lo carga en memoria, de forma idempotente y
/// serializada. Se lanza al elegir el modelo local (también si se omitió la guía o si
/// hay una API configurada y el usuario quiere probar Kitsune Power).
pub async fn warm_up(on_progress: &mut (dyn FnMut(LocalProgress) + Send)) -> Result<(), LlmError> {
    if WARM_IN_FLIGHT.swap(true, Ordering::SeqCst) {
        return Ok(());
    }
    let _guard = WarmGuard;
    let cancel = Arc::new(AtomicBool::new(false));
    let _model = ensure_model(&cancel, on_progress).await?;
    on_progress(LocalProgress {
        phase: LocalModelPhase::Ready,
        bytes: 0,
        total: 0,
        message: Some("Kitsune Power listo · Kitsune 1.0 0.8B".to_string()),
    });
    Ok(())
}

struct WarmGuard;

impl Drop for WarmGuard {
    fn drop(&mut self) {
        WARM_IN_FLIGHT.store(false, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn textos(eventos: &[StreamEvent]) -> String {
        eventos
            .iter()
            .filter_map(|event| match event {
                StreamEvent::TextDelta(delta) => Some(delta.as_str()),
                _ => None,
            })
            .collect()
    }

    fn razonamientos(eventos: &[StreamEvent]) -> String {
        eventos
            .iter()
            .filter_map(|event| match event {
                StreamEvent::ReasoningDelta(delta) => Some(delta.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn preserva_el_ultimo_sufijo_que_puede_ser_etiqueta() {
        assert_eq!(partial_suffix_len("hola<thi", OPEN_THINK), 4);
        assert_eq!(partial_suffix_len("hola", OPEN_THINK), 0);
        assert_eq!(partial_suffix_len("ab<", OPEN_THINK), 1);
    }

    #[test]
    fn texto_normal_y_think_corto_pasan_intactos() {
        let mut filter = ThinkFilter::default();
        let mut eventos = Vec::new();
        let mut emit = |ev: StreamEvent| eventos.push(ev);
        filter.push_text("Hola ", &mut emit);
        filter.push_text(OPEN_THINK, &mut emit);
        filter.push_text("pienso corto", &mut emit);
        filter.push_text(CLOSE_THINK, &mut emit);
        filter.push_text(" respuesta", &mut emit);
        filter.finish(&mut emit);
        let esperado = format!("Hola {OPEN_THINK}pienso corto{CLOSE_THINK} respuesta");
        assert_eq!(textos(&eventos), esperado);
        assert!(!filter.aborted());
    }

    #[test]
    fn freno_corta_el_think_a_300_tokens_y_cierra_el_bloque() {
        let mut filter = ThinkFilter::default();
        let mut eventos = Vec::new();
        {
            let mut emit = |ev: StreamEvent| eventos.push(ev);
            let largo = "x".repeat(THINK_BUDGET_CHARS + 500);
            filter.push_text(OPEN_THINK, &mut emit);
            filter.push_text(&largo, &mut emit);
        }
        {
            let salida_parcial = textos(&eventos);
            assert!(salida_parcial.contains("…"));
            assert!(salida_parcial.ends_with(CLOSE_THINK));
            assert!(!salida_parcial.contains(&"x".repeat(THINK_BUDGET_CHARS + 1)));
        }
        {
            let mut emit = |ev: StreamEvent| eventos.push(ev);
            filter.push_text("basura en bucle", &mut emit);
            filter.push_text(CLOSE_THINK, &mut emit);
            filter.push_text("respuesta final", &mut emit);
            filter.finish(&mut emit);
        }
        let salida = textos(&eventos);
        assert!(!salida.contains("basura en bucle"));
        assert!(salida.ends_with("respuesta final"));
    }

    #[test]
    fn bucle_sin_cierre_corta_la_generacion() {
        let mut filter = ThinkFilter::default();
        let mut eventos = Vec::new();
        let mut emit = |ev: StreamEvent| eventos.push(ev);
        filter.push_text(OPEN_THINK, &mut emit);
        let total = THINK_BUDGET_CHARS + MAX_DROP_AFTER_BRAKE_CHARS + 1000;
        filter.push_text(&"y".repeat(total), &mut emit);
        assert!(
            filter.aborted(),
            "debe cortar si el modelo no cierra el bloque"
        );
        assert!(textos(&eventos).contains(CLOSE_THINK));
    }

    #[test]
    fn freno_en_reasoning_content() {
        let mut filter = ThinkFilter::default();
        let mut eventos = Vec::new();
        {
            let mut emit = |ev: StreamEvent| eventos.push(ev);
            filter.push_reasoning(&"z".repeat(THINK_BUDGET_CHARS + 100), &mut emit);
            filter.push_reasoning("no debe pasar", &mut emit);
        }
        let salida = razonamientos(&eventos);
        assert!(salida.ends_with("…"));
        assert!(!salida.contains(&"z".repeat(THINK_BUDGET_CHARS + 1)));
        assert_eq!(textos(&eventos), "");
    }

    #[test]
    fn extractor_convierte_tool_call_json_en_delta() {
        let mut extractor = ToolTagExtractor::default();
        let mut eventos = Vec::new();
        let mut emit = |ev: StreamEvent| eventos.push(ev);
        extractor.push_text("Voy a leerlo. <tool_", &mut emit);
        extractor.push_text(
            "call>{\"name\":\"read_file\",\"arguments\":{\"path\":\"a.rs\"}}</tool_",
            &mut emit,
        );
        extractor.push_text("call>", &mut emit);
        extractor.finish(&mut emit);
        let texto = textos(&eventos);
        assert!(texto.contains("Voy a leerlo."));
        assert!(!texto.contains("tool_call"));
        let delta = eventos.iter().find_map(|ev| match ev {
            StreamEvent::ToolCallDelta {
                index,
                name,
                arguments_delta,
                ..
            } => Some((*index, name.clone(), arguments_delta.clone())),
            _ => None,
        });
        let (index, name, args) = delta.expect("delta de herramienta");
        assert_eq!(index, 0);
        assert_eq!(name.as_deref(), Some("read_file"));
        let parsed: Value = serde_json::from_str(&args).unwrap();
        assert_eq!(parsed["path"], "a.rs");
    }

    #[test]
    fn extractor_no_pierde_texto_si_la_etiqueta_queda_abierta() {
        let mut extractor = ToolTagExtractor::default();
        let mut eventos = Vec::new();
        let mut emit = |ev: StreamEvent| eventos.push(ev);
        extractor.push_text("texto y <tool_call>{\"name\":", &mut emit);
        extractor.finish(&mut emit);
        assert!(textos(&eventos).contains("texto y"));
        assert!(
            eventos
                .iter()
                .all(|ev| !matches!(ev, StreamEvent::ToolCallDelta { .. }))
        );
    }

    #[test]
    fn detectar_gpu_no_entra_en_panico() {
        let _ = detect_nvidia_gpu();
        let _ = detect_apple_metal();
        let _ = gpu_enabled();
    }

    #[test]
    fn floor_boundary_respeta_utf8() {
        let texto = "aé";
        assert_eq!(floor_char_boundary(texto, 1), 1);
        assert_eq!(floor_char_boundary(texto, 2), 1);
        assert_eq!(floor_char_boundary(texto, 3), 3);
    }
}
