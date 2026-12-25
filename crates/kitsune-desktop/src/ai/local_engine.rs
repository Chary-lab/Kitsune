//! Motor LLM local gratuito ("Modo Gratuito Comunitario"): modelo **Kitsune 1.0.0-0.8B**
//! servido por el host embebido **Kitsune Power** (`llama.cpp` vía `llama-cpp-2` + GGUF).
//!
//! - Todo corre compilado dentro del binario (sin `ollama`, `llama-server` ni binarios externos).
//! - La primera vez descarga la base limpia `Qwen3.5-0.8B-Q4_K_M.gguf` (~533 MB) desde Hugging
//!   Face con progreso hacia la UI (`LocalProgress`) y la cachea en `<state_dir>/models/` bajo la
//!   identidad Kitsune 1.0.0-0.8B. Si se configura el repo comunitario del Flywheel
//!   (`KITSUNE_MODEL_REPO`), descarga `Kitsune-1.0-0.8B-Q4_K_M.gguf` y lo actualiza al cambiar
//!   la revisión `main`.
//! - GPU/CPU automático: si el binario se compiló con `--features gpu-cuda` / `gpu-metal` y se
//!   detecta NVIDIA (`nvcuda.dll` / `libcuda.so`) o Apple Metal, se descargan capas a la GPU;
//!   si falla o no existe, se cae silenciosamente a CPU multihilo.
//! - Apagado automático: al cambiar a un modelo de API se llama a [`unload`] y se libera el GGUF
//!   y el contexto; el motor solo se inicializa cuando se selecciona Kitsune Power.
//! - Anti-bucle: con `temperature=0.6`, `top_p=0.95`, `presence_penalty=1.5`, el pensamiento
//!   (`…`) se limita a 300 tokens; al excederlo se corta, se cierra el bloque y se marca
//!   el turno como `en_bucle` (el evaluador del Data Flywheel lo descarta).

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use futures::StreamExt;
use llama_cpp_2::context::params::LlamaContextParams;
use llama_cpp_2::llama_backend::LlamaBackend;
use llama_cpp_2::llama_batch::LlamaBatch;
use llama_cpp_2::model::{LlamaModel, params::LlamaModelParams};
use llama_cpp_2::sampling::LlamaSampler;
use serde_json::Value;
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;

use crate::agent::client::{CancelFlag, ChatRequest, LlmError, StreamEvent, StreamOutcome};
use crate::agent::context::Role;
use crate::agent::events::LocalModelPhase;

/// Repo GGUF base por defecto (cero configuración, primera ejecución): base limpia.
pub const BASE_MODEL_REPO: &str = "unsloth/Qwen3.5-0.8B-GGUF";
/// Archivo GGUF base (~533 MB) con cuantización K estándar.
pub const BASE_MODEL_FILE: &str = "Qwen3.5-0.8B-Q4_K_M.gguf";
/// Nombre del GGUF comunitario (Kitsune 1.0.0-0.8B) publicado por el Data Flywheel.
pub const KITSUNE_MODEL_FILE: &str = "Kitsune-1.0-0.8B-Q4_K_M.gguf";
/// Repo comunitario por defecto para Kitsune Power (auto-actualización sin configuración).
pub const DEFAULT_COMMUNITY_MODEL_REPO: &str = "recargarcod1/Kitsune-1.0-0.8B-GGUF";

/// Presupuesto máximo de pensamiento por bloque `…` (en tokens aproximados).
pub const THINK_BUDGET_TOKENS: usize = 300;
/// Aproximación de caracteres por token para medir el pensamiento en streaming.
const CHARS_PER_TOKEN: usize = 4;
const THINK_BUDGET_CHARS: usize = THINK_BUDGET_TOKENS * CHARS_PER_TOKEN;
/// Tras frenar un bucle de pensamiento, si el modelo sigue sin cerrar `…` durante
/// estos caracteres se corta la generación para no quemar CPU.
const MAX_DROP_AFTER_BRAKE_CHARS: usize = 6_000;
/// Paso mínimo de bytes entre eventos de progreso de descarga.
const PROGRESS_STEP_BYTES: u64 = 256 * 1024;
/// Contexto máximo del motor local (coincide con `models.rs` para compactar a tiempo).
const LOCAL_CONTEXT_TOKENS: u32 = 8_192;
/// Tamaño máximo de lote de prompt por decode (memoria estable en CPU/GPU).
const PROMPT_BATCH_TOKENS: usize = 512;
const OPEN_THINK: &str = concat!("<", "think", ">");
const CLOSE_THINK: &str = concat!("</", "think", ">");

static ENGINE: OnceLock<tokio::sync::Mutex<Option<LoadedEngine>>> = OnceLock::new();
static BACKEND: OnceLock<LlamaBackend> = OnceLock::new();
static PREPARE_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
static BRAKE_COUNT: AtomicU64 = AtomicU64::new(0);
static WARM_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
static DEVICE_LABEL: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
static CURRENT_VERSION: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

struct LoadedEngine {
    key: String,
    model: Arc<LlamaModel>,
    /// Firma `repo:archivo` del origen con el que se cargó (para la comprobación periódica).
    source_sig: String,
    /// Última vez que se consultó la revisión en Hugging Face (auto-actualización del GGUF).
    checked_at: Instant,
    /// Versión SemVer del GGUF cargado (p. ej. 1.0.0 o 1.1.0).
    version: String,
    /// Hay una revisión nueva ya descargada en caché, lista para instalarse en el próximo turno.
    update_ready: bool,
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
}

impl ModelSource {
    /// Fuente efectiva del GGUF: `KITSUNE_MODEL_REPO` (repo comunitario del Flywheel) y
    /// `KITSUNE_MODEL_FILE`, o la base `unsloth/Qwen3.5-0.8B-GGUF`. `HF_TOKEN` se usa si el
    /// repo es privado.
    fn from_env() -> Self {
        let repo = env_nonempty("KITSUNE_MODEL_REPO")
            .or_else(|| env_nonempty("KITSUNE_COMMUNITY_MODEL_REPO"))
            .unwrap_or_else(|| DEFAULT_COMMUNITY_MODEL_REPO.to_string());
        let file = env_nonempty("KITSUNE_MODEL_FILE").unwrap_or_else(|| {
            if repo == BASE_MODEL_REPO {
                BASE_MODEL_FILE.to_string()
            } else {
                KITSUNE_MODEL_FILE.to_string()
            }
        });
        Self { repo, file }
    }
}

#[derive(Clone, Debug)]
struct PreparedModel {
    key: String,
    model_path: PathBuf,
    version: String,
}

fn set_device_label(label: Option<&str>) {
    if let Ok(mut guard) = DEVICE_LABEL.lock() {
        *guard = label.map(str::to_string);
    }
}

fn set_current_version(version: &str) {
    if let Ok(mut guard) = CURRENT_VERSION.lock() {
        *guard = Some(version.to_string());
    }
}

/// Etiqueta visible del modelo local con su SemVer actual (`Kitsune 1.0.0-0.8B`,
/// `Kitsune 1.1.0-0.8B`, ?).
pub fn current_model_label() -> String {
    let version = CURRENT_VERSION
        .lock()
        .ok()
        .and_then(|guard| guard.clone())
        .unwrap_or_else(|| "1.0.0".to_string());
    format!("Kitsune {version}-0.8B")
}

fn device_label() -> String {
    DEVICE_LABEL
        .lock()
        .ok()
        .and_then(|guard| guard.clone())
        .unwrap_or_else(|| "CPU multihilo".to_string())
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

fn backend() -> Result<&'static LlamaBackend, LlmError> {
    if let Some(backend) = BACKEND.get() {
        return Ok(backend);
    }
    let backend = LlamaBackend::init()
        .map_err(|err| LlmError::Config(format!("llama.cpp backend: {err}")))?;
    let _ = BACKEND.set(backend);
    BACKEND
        .get()
        .ok_or_else(|| LlmError::Config("llama.cpp backend no inicializado".to_string()))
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

/// Busca un GGUF ya descargado para usar sin red (prefiere la revisión anotada).
fn gguf_en_cache(dir: &std::path::Path, file: &str, cached_rev: Option<&str>) -> Option<(PathBuf, String)> {
    if let Some(rev) = cached_rev {
        let candidate = dir.join(format!("{rev}__{file}"));
        if candidate.is_file() {
            return Some((candidate, rev.to_string()));
        }
    }
    let legacy = dir.join(file);
    if legacy.is_file() {
        let rev = cached_rev.unwrap_or("cache").to_string();
        return Some((legacy, rev));
    }
    let suffix = format!("__{file}");
    let entries = std::fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(rev) = name.strip_suffix(&suffix)
            && entry.path().is_file()
            && !rev.is_empty()
        {
            return Some((entry.path(), rev.to_string()));
        }
    }
    None
}

/// Asegura el GGUF en caché local, descargándolo con progreso si hace falta.
/// Cada revisión se guarda en un archivo propio (`<rev>__<archivo>`) para poder descargar
/// una actualización en segundo plano sin tocar el GGUF que está cargado en memoria.
async fn prepare_model(
    source: &ModelSource,
    cancel: &CancelFlag,
    on_progress: &mut (dyn FnMut(LocalProgress) + Send),
) -> Result<PreparedModel, LlmError> {
    on_progress(LocalProgress {
        phase: LocalModelPhase::Checking,
        bytes: 0,
        total: 0,
        message: Some("Kitsune Power · comprobando Kitsune 1.0.0-0.8B…".to_string()),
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
    let revision_path = dir.join("revision.txt");
    let cached_revision = std::fs::read_to_string(&revision_path)
        .ok()
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty());

    let revision = match resolve_revision(&client, source, token.as_deref()).await {
        Ok(revision) => revision,
        Err(err) => {
            if let Some((path, cached)) = gguf_en_cache(&dir, &source.file, cached_revision.as_deref()) {
                // Sin red pero con el modelo ya descargado: se usa la caché tal cual.
                let bytes = path.metadata().map(|meta| meta.len()).unwrap_or(0);
                on_progress(LocalProgress {
                    phase: LocalModelPhase::Checking,
                    bytes,
                    total: bytes,
                    message: Some("Sin conexión: usando Kitsune 1.0.0-0.8B en caché.".to_string()),
                });
                let version = std::fs::read_to_string(dir.join("version.txt"))
                    .ok()
                    .map(|text| text.trim().to_string())
                    .filter(|text| !text.is_empty())
                    .unwrap_or_else(|| "1.0.0".to_string());
                return Ok(PreparedModel {
                    key: format!("{}@{}:{}", source.repo, cached, source.file),
                    model_path: path,
                    version,
                });
            }
            return Err(err);
        }
    };

    let target = dir.join(format!("{revision}__{}", source.file));
    let key = format!("{}@{}:{}", source.repo, revision, source.file);
    let version = fetch_version(&client, source, &revision, token.as_deref())
        .await
        .unwrap_or_else(|| "1.0.0".to_string());
    let _ = std::fs::write(dir.join("version.txt"), &version);
    if target.is_file() {
        return Ok(PreparedModel {
            key,
            model_path: target,
            version,
        });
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
                "Kitsune Power · descargando Kitsune 1.0.0-0.8B ({:.0} MB)",
                total as f64 / 1_048_576.0
            )),
        });
    }
    let part = dir.join(format!("{revision}__{}.part", source.file));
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
                    "Kitsune Power · descargando Kitsune 1.0.0-0.8B{percent}…"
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
        message: Some("Kitsune 1.0.0-0.8B descargado; cargando en Kitsune Power…".to_string()),
    });
    Ok(PreparedModel {
        key,
        model_path: target,
        version,
    })
}

/// Carga el GGUF en `llama.cpp`, descargando capas a GPU si `use_gpu` está activo.
async fn load_model(
    prepared: &PreparedModel,
    use_gpu: bool,
) -> Result<LlamaModel, String> {
    let backend = backend().map_err(|err| clean_error(&err.to_string()))?;
    let model_path = prepared.model_path.clone();
    tokio::task::spawn_blocking(move || {
        let mut params = LlamaModelParams::default();
        if use_gpu {
            params = params.with_n_gpu_layers(1000);
        }
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            LlamaModel::load_from_file(backend, &model_path, &params)
        }))
        .map_err(|_| "pánico interno al cargar el modelo (llama.cpp)".to_string())?
        .map_err(|err| clean_error(&err.to_string()))
    })
    .await
    .map_err(|err| format!("tarea de carga interrumpida: {err}"))?
}

/// Carga el GGUF en `llama.cpp` (GPU si procede; si falla, CPU multihilo en silencio).
async fn build_engine(
    prepared: &PreparedModel,
    on_progress: &mut (dyn FnMut(LocalProgress) + Send),
) -> Result<(LlamaModel, bool), LlmError> {
    let use_gpu = gpu_enabled();
    let loading_msg = if use_gpu {
        "Kitsune Power · cargando Kitsune 1.0.0-0.8B (GPU)…"
    } else {
        "Kitsune Power · cargando Kitsune 1.0.0-0.8B (CPU multihilo)…"
    };
    on_progress(LocalProgress {
        phase: LocalModelPhase::Loading,
        bytes: 0,
        total: 0,
        message: Some(loading_msg.to_string()),
    });
    let mut errors: Vec<String> = Vec::new();
    if use_gpu {
        match load_model(prepared, true).await {
            Ok(model) => return Ok((model, true)),
            Err(err) => {
                errors.push(format!("GPU: {err}"));
                on_progress(LocalProgress {
                    phase: LocalModelPhase::Loading,
                    bytes: 0,
                    total: 0,
                    message: Some(
                        "GPU no disponible para Kitsune Power; usando CPU multihilo.".to_string(),
                    ),
                });
            }
        }
    }
    match load_model(prepared, false).await {
        Ok(model) => Ok((model, false)),
        Err(err) => {
            errors.push(format!("CPU: {err}"));
            Err(LlmError::Network(format!(
                "no se pudo cargar Kitsune 1.0.0-0.8B en Kitsune Power: {}",
                errors.join(" | ")
            )))
        }
    }
}

async fn ensure_model(
    cancel: &CancelFlag,
    on_progress: &mut (dyn FnMut(LocalProgress) + Send),
) -> Result<Arc<LlamaModel>, LlmError> {
    let cell = ENGINE.get_or_init(|| tokio::sync::Mutex::new(None));
    let mut guard = cell.lock().await;
    let source = ModelSource::from_env();
    let source_sig = format!("{}:{}", source.repo, source.file);
    let fallback_sig = format!("{source_sig}|fallback-base");
    // Auto-actualización perezosa: no se consulta Hugging Face en cada turno. La revisión
    // se comprueba como mucho cada `KITSUNE_MODEL_CHECK_SECS` (6 h por defecto; 0 = siempre).
    let check_secs = env_nonempty("KITSUNE_MODEL_CHECK_SECS")
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(6 * 3600);
    if let Some(loaded) = guard.as_ref()
        && !loaded.update_ready
        && (loaded.source_sig == source_sig || loaded.source_sig == fallback_sig)
        && (check_secs == 0 || loaded.checked_at.elapsed().as_secs() < check_secs)
    {
        return Ok(loaded.model.clone());
    }
    let mut effective_sig = source_sig.clone();
    let prepared = {
        let prepare_lock = PREPARE_LOCK.get_or_init(|| tokio::sync::Mutex::new(()));
        let _prepare_guard = prepare_lock.lock().await;
        match prepare_model(&source, cancel, on_progress).await {
            Ok(prepared) => prepared,
            Err(err) if !matches!(err, LlmError::Cancelled) && source.repo != BASE_MODEL_REPO => {
                // Red de seguridad: si el repo comunitario aún no tiene GGUF o falla, se usa la base
                // limpia 1.0.0 y se reintenta el comunitario tras el TTL.
                effective_sig = fallback_sig.clone();
                let base = ModelSource {
                    repo: BASE_MODEL_REPO.to_string(),
                    file: BASE_MODEL_FILE.to_string(),
                };
                prepare_model(&base, cancel, on_progress).await?
            }
            Err(err) => return Err(err),
        }
    };
    if let Some(loaded) = guard.as_ref()
        && loaded.key == prepared.key
    {
        let model = loaded.model.clone();
        set_current_version(&prepared.version);
        if let Some(loaded) = guard.as_mut() {
            loaded.version = prepared.version.clone();
        }
        loaded_refresh(&mut guard, &effective_sig);
        on_progress(LocalProgress {
            phase: LocalModelPhase::Ready,
            bytes: 0,
            total: 0,
            message: Some(format!(
                "Kitsune Power listo · {} ({})",
                current_model_label(),
                device_label()
            )),
        });
        return Ok(model);
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(LlmError::Cancelled);
    }
    let (model, used_gpu) = build_engine(&prepared, on_progress).await?;
    let model = Arc::new(model);
    set_device_label(Some(if used_gpu { "GPU" } else { "CPU multihilo" }));
    set_current_version(&prepared.version);
    *guard = Some(LoadedEngine {
        key: prepared.key.clone(),
        model: model.clone(),
        source_sig: effective_sig,
        checked_at: Instant::now(),
        version: prepared.version.clone(),
        update_ready: false,
    });
    on_progress(LocalProgress {
        phase: LocalModelPhase::Ready,
        bytes: 0,
        total: 0,
        message: Some(format!(
            "Kitsune Power listo · {} ({})",
            current_model_label(),
            device_label()
        )),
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

/// Apaga el motor local y libera el GGUF/contexto (se llama al cambiar a un modelo de API).
pub async fn unload() {
    if let Some(cell) = ENGINE.get() {
        let mut guard = cell.lock().await;
        if guard.take().is_some() {
            set_device_label(None);
        }
    }
}

/// Informaci?n de una actualizaci?n descargada en segundo plano.
#[derive(Clone, Debug)]
pub struct UpdateInfo {
    pub version: String,
}

async fn fetch_version(
    client: &reqwest::Client,
    source: &ModelSource,
    revision: &str,
    token: Option<&str>,
) -> Option<String> {
    let url = format!(
        "https://huggingface.co/{}/resolve/{}/version.json",
        source.repo, revision
    );
    let mut request = client
        .get(&url)
        .timeout(Duration::from_secs(15))
        .header(reqwest::header::USER_AGENT, "Kitsune/0.1 (local engine)");
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    let response = request.send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    let body: Value = response.json().await.ok()?;
    body.get("version")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// Comprueba si hay una revisi?n nueva de Kitsune Power y la descarga en segundo plano sin
/// tocar el GGUF cargado. El siguiente turno local la instalar? autom?ticamente.
pub async fn prefetch_update_if_any() -> Result<Option<UpdateInfo>, LlmError> {
    let Some(cell) = ENGINE.get() else {
        return Ok(None);
    };
    let (loaded_key, loaded_sig) = {
        let guard = cell.lock().await;
        let Some(loaded) = guard.as_ref() else {
            return Ok(None);
        };
        if loaded.update_ready {
            return Ok(None);
        }
        (loaded.key.clone(), loaded.source_sig.clone())
    };
    let source = ModelSource::from_env();
    let expected_sig = format!("{}:{}", source.repo, source.file);
    if loaded_sig != expected_sig && loaded_sig != format!("{expected_sig}|fallback-base") {
        return Ok(None);
    }
    let token = env_nonempty("HF_TOKEN");
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .user_agent("Kitsune/0.1 (local engine)")
        .build()
        .map_err(|err| LlmError::Config(format!("cliente HTTP local: {err}")))?;
    let revision = resolve_revision(&client, &source, token.as_deref()).await?;
    let target_key = format!("{}@{}:{}", source.repo, revision, source.file);
    if target_key == loaded_key {
        return Ok(None);
    }
    let cancel = Arc::new(AtomicBool::new(false));
    let prepared = {
        let prepare_lock = PREPARE_LOCK.get_or_init(|| tokio::sync::Mutex::new(()));
        let _prepare_guard = prepare_lock.lock().await;
        let mut no_progress = |_progress: LocalProgress| {};
        prepare_model(&source, &cancel, &mut no_progress).await?
    };
    if prepared.key == loaded_key {
        return Ok(None);
    }
    let version = fetch_version(&client, &source, &revision, token.as_deref())
        .await
        .unwrap_or_else(|| revision.chars().take(8).collect());
    let mut guard = cell.lock().await;
    if let Some(loaded) = guard.as_mut()
        && loaded.key == loaded_key
    {
        loaded.update_ready = true;
        let _ = revision;
        return Ok(Some(UpdateInfo { version }));
    }
    Ok(None)
}

/// Detecta saludos, agradecimientos o despedidas cortas para responder sin herramientas.
/// El modelo local `1.1.0` se entrenó solo con trayectorias de tool calls y, sin este
/// filtro, intenta buscar en la web o ejecutar shell incluso ante un simple «hola».
fn es_social_simple(texto: &str) -> bool {
    let limpio = texto.trim();
    if limpio.is_empty() || limpio.chars().count() > 90 {
        return false;
    }
    let normalizado: String = limpio
        .to_lowercase()
        .chars()
        .map(|c| match c {
            'á' | 'à' | 'ä' | 'â' => 'a',
            'é' | 'è' | 'ë' | 'ê' => 'e',
            'í' | 'ì' | 'ï' | 'î' => 'i',
            'ó' | 'ò' | 'ö' | 'ô' => 'o',
            'ú' | 'ù' | 'ü' | 'û' => 'u',
            'ñ' => 'n',
            c if c.is_alphanumeric() => c,
            _ => ' ',
        })
        .collect();
    let mut tokens = normalizado.split_whitespace().peekable();
    if tokens.peek().is_none() {
        return false;
    }
    tokens.all(|t| {
        matches!(
            t,
            "hola"
                | "buenas"
                | "buenos"
                | "buen"
                | "dia"
                | "dias"
                | "tarde"
                | "tardes"
                | "noche"
                | "noches"
                | "que"
                | "tal"
                | "como"
                | "estas"
                | "esta"
                | "vas"
                | "hey"
                | "hi"
                | "hello"
                | "saludos"
                | "kitsune"
                | "gracias"
                | "muchas"
                | "mil"
                | "thanks"
                | "thank"
                | "you"
                | "adios"
                | "hasta"
                | "luego"
                | "pronto"
                | "chao"
                | "bye"
                | "vale"
                | "ok"
                | "okey"
                | "perfecto"
                | "genial"
                | "bien"
                | "excelente"
                | "claro"
                | "por"
                | "favor"
                | "de"
                | "nada"
                | "gusto"
                | "amigo"
                | "amiga"
        )
    })
}

fn ultimo_mensaje_social(req: &ChatRequest) -> bool {
    match req.messages.last() {
        Some(msg) if msg.role == Role::User && msg.attachments.is_empty() => {
            es_social_simple(&msg.content)
        }
        _ => false,
    }
}

fn respuesta_social_fallback(texto: &str) -> &'static str {
    let t = texto.to_lowercase();
    if t.contains("gracias") || t.contains("thanks") {
        "¡De nada! ¿En qué más puedo ayudarte?"
    } else if t.contains("adios")
        || t.contains("chao")
        || t.contains("hasta")
        || t.contains("bye")
    {
        "¡Hasta luego! Cuando quieras seguimos."
    } else {
        "¡Hola! ¿En qué puedo ayudarte hoy?"
    }
}

/// Construye el prompt ChatML de Qwen3.5 con pensamiento activado a partir de la petición
/// del harness. Los resultados de herramientas se envuelven en `<tool_response>` para
/// coincidir con el formato usado al entrenar.
fn construir_prompt(req: &ChatRequest) -> String {
    let mut system_text = if req.project.trim().is_empty() {
        req.system.clone()
    } else {
        format!("{}\n\n{}", req.system, req.project)
    };
    if ultimo_mensaje_social(req) {
        system_text.push_str(
            "\n\n# Instrucción prioritaria para este turno\nEl usuario solo te saluda, agradece o se despide. Responde directamente en texto, en español, con naturalidad; NO uses herramientas, NO busques en la web y NO verifiques el proyecto.",
        );
    }
    let mut out = String::new();
    if !system_text.trim().is_empty() {
        out.push_str("<|im_start|>system\n");
        out.push_str(system_text.trim());
        out.push_str("<|im_end|>\n");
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
                out.push_str("<|im_start|>user\n");
                out.push_str(text.trim());
                out.push_str("<|im_end|>\n");
            }
            Role::Assistant => {
                let mut body = String::new();
                if let Some(reasoning) = msg
                    .reasoning
                    .as_deref()
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                {
                    body.push_str(OPEN_THINK);
                    body.push('\n');
                    body.push_str(reasoning);
                    body.push('\n');
                    body.push_str(CLOSE_THINK);
                    body.push_str("\n\n");
                }
                let content = msg.content.trim();
                if !content.is_empty() {
                    body.push_str(content);
                }
                for call in &msg.tool_calls {
                    let name = serde_json::to_string(&call.name)
                        .unwrap_or_else(|_| "\"tool\"".to_string());
                    let arguments = serde_json::from_str::<Value>(&call.arguments)
                        .map(|value| value.to_string())
                        .unwrap_or_else(|_| "\"\"".to_string());
                    if !body.is_empty() && !body.ends_with('\n') {
                        body.push('\n');
                    }
                    body.push_str(&format!(
                        "<tool_call>{{\"name\": {name}, \"arguments\": {arguments}}}</tool_call>"
                    ));
                }
                if body.trim().is_empty() {
                    continue;
                }
                out.push_str("<|im_start|>assistant\n");
                out.push_str(&body);
                out.push_str("<|im_end|>\n");
            }
            Role::Tool => {
                let name = msg.tool_name.as_deref().unwrap_or("tool");
                out.push_str("<|im_start|>user\n<tool_response>\n[Resultado de la herramienta `");
                out.push_str(name);
                out.push_str("`]\n");
                out.push_str(msg.content.trim());
                out.push_str("\n</tool_response><|im_end|>\n");
            }
        }
    }
    out.push_str("<|im_start|>assistant\n");
    out.push_str(OPEN_THINK);
    out.push('\n');
    out
}

/// Genera tokens con `llama.cpp` y los envía por el canal como texto UTF-8.
fn generar_llama(
    model: Arc<LlamaModel>,
    prompt: String,
    max_new_tokens: usize,
    cancel: CancelFlag,
    stop: Arc<AtomicBool>,
    tx: mpsc::UnboundedSender<Result<String, String>>,
) {
    let result = (|| -> Result<(), String> {
        let backend = backend().map_err(|err| clean_error(&err.to_string()))?;
        let threads = std::thread::available_parallelism()
            .map(|n| n.get() as i32)
            .unwrap_or(4)
            .clamp(2, 8);
        let ctx_params = LlamaContextParams::default()
            .with_n_ctx(std::num::NonZeroU32::new(LOCAL_CONTEXT_TOKENS))
            .with_n_threads(threads)
            .with_n_threads_batch(threads);
        let mut ctx = model
            .new_context(backend, ctx_params)
            .map_err(|err| clean_error(&err.to_string()))?;
        let tokens = model.vocab().tokenize(prompt.as_bytes(), true, true);
        let n_ctx = ctx.n_ctx() as usize;
        if tokens.len() >= n_ctx {
            return Err(format!(
                "la conversación supera el contexto del modelo local ({n_ctx} tokens); compacta o acorta el mensaje"
            ));
        }
        let max_new = max_new_tokens
            .min(n_ctx.saturating_sub(tokens.len()))
            .max(1);

        let mut batch = LlamaBatch::new(PROMPT_BATCH_TOKENS, 1);
        let total = tokens.len();
        for (chunk_idx, chunk) in tokens.chunks(PROMPT_BATCH_TOKENS).enumerate() {
            if cancel.load(Ordering::Relaxed) || stop.load(Ordering::Relaxed) {
                return Ok(());
            }
            batch.clear();
            for (j, token) in chunk.iter().enumerate() {
                let pos = chunk_idx * PROMPT_BATCH_TOKENS + j;
                let is_last = pos == total - 1;
                batch
                    .add(*token, pos as i32, &[0], is_last)
                    .map_err(|err| clean_error(&err.to_string()))?;
            }
            ctx.decode(&mut batch)
                .map_err(|err| format!("llama.cpp decode: {}", clean_error(&err.to_string())))?;
        }

        let mut sampler = LlamaSampler::chain_simple([
            LlamaSampler::penalties(model.n_vocab(), 256, 1.0, 0.0, 1.5),
            LlamaSampler::top_k(20),
            LlamaSampler::top_p(0.95, 1),
            LlamaSampler::min_p(0.0, 1),
            LlamaSampler::temp(0.6),
            LlamaSampler::dist(0x4b49_5453),
        ]);
        let mut pos = total;
        let mut pending: Vec<u8> = Vec::new();
        for _ in 0..max_new {
            if cancel.load(Ordering::Relaxed) || stop.load(Ordering::Relaxed) {
                break;
            }
            let token = sampler.sample(&ctx, batch.n_tokens() - 1);
            sampler.accept(token);
            if model.vocab().is_eog(token) {
                break;
            }
            pending.extend_from_slice(&model.vocab().token_to_piece(token, true, None));
            loop {
                match std::str::from_utf8(&pending) {
                    Ok(text) => {
                        if !text.is_empty() && tx.send(Ok(text.to_string())).is_err() {
                            return Ok(());
                        }
                        pending.clear();
                        break;
                    }
                    Err(err) => {
                        let valid = err.valid_up_to();
                        if valid > 0 {
                            let text =
                                std::str::from_utf8(&pending[..valid]).unwrap_or("").to_string();
                            pending.drain(..valid);
                            if !text.is_empty() && tx.send(Ok(text)).is_err() {
                                return Ok(());
                            }
                            continue;
                        }
                        if let Some(len) = err.error_len() {
                            pending.drain(..len);
                            if tx.send(Ok("\u{FFFD}".to_string())).is_err() {
                                return Ok(());
                            }
                            continue;
                        }
                        break;
                    }
                }
            }
            if cancel.load(Ordering::Relaxed) || stop.load(Ordering::Relaxed) {
                break;
            }
            batch.clear();
            batch
                .add(token, pos as i32, &[0], true)
                .map_err(|err| clean_error(&err.to_string()))?;
            pos += 1;
            ctx.decode(&mut batch)
                .map_err(|err| format!("llama.cpp decode: {}", clean_error(&err.to_string())))?;
        }
        if !pending.is_empty() {
            let text = String::from_utf8_lossy(&pending).into_owned();
            let _ = tx.send(Ok(text));
        }
        Ok(())
    })();
    if let Err(err) = result {
        let _ = tx.send(Err(err));
    }
}

/// Ejecuta un turno contra el modelo local (llama.cpp) con streaming y herramientas.
///
/// Firma compatible con el bucle del motor: emite `StreamEvent` (texto, razonamiento,
/// tool calls) y `LocalProgress` (descarga/carga) mientras corre en la tarea del turno.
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
    // Fast-path social: el modelo 1.1.0 se entrenó solo con tool calls y ante un simple
    // «hola» intentaba buscar en la web o ejecutar shell. Responder saludos/agradecimientos/
    // despedidas aquí evita herramientas, alucinaciones y cómputo innecesario.
    if ultimo_mensaje_social(req) {
        let texto = req
            .messages
            .last()
            .map(|msg| respuesta_social_fallback(&msg.content))
            .unwrap_or("¡Hola! ¿En qué puedo ayudarte hoy?");
        on_event(StreamEvent::TextDelta(texto.to_string()));
        on_event(StreamEvent::Done);
        return Ok(StreamOutcome::default());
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
    let prompt = construir_prompt(req);
    let max_new = req.max_tokens.clamp(64, 4096) as usize;
    let stop = Arc::new(AtomicBool::new(false));
    let (tx, mut rx) = mpsc::unbounded_channel::<Result<String, String>>();
    let cancel_bg = cancel.clone();
    let stop_bg = stop.clone();
    tokio::task::spawn_blocking(move || {
        generar_llama(model, prompt, max_new, cancel_bg, stop_bg, tx);
    });

    let outcome = StreamOutcome::default();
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
    // El prompt ya termina con el bloque de pensamiento abierto (`OPEN_THINK\n`), así que
    // la generación empieza directamente con el razonamiento; lo abrimos en el filtro para
    // que aplique el presupuesto de 300 tokens y lo entregue como bloque `…`.
    filter.push_text(OPEN_THINK, &mut emit_filtered);

    while let Some(item) = rx.recv().await {
        if cancel.load(Ordering::Relaxed) {
            stop.store(true, Ordering::Relaxed);
            return Err(LlmError::Cancelled);
        }
        match item {
            Ok(text) => {
                filter.push_text(&text, &mut emit_filtered);
                if filter.aborted() {
                    stop.store(true, Ordering::Relaxed);
                    break;
                }
            }
            Err(err) => {
                stop.store(true, Ordering::Relaxed);
                filter.finish(&mut emit_filtered);
                emit_filtered(StreamEvent::Done);
                return Err(LlmError::Protocol(clean_error(&err)));
            }
        }
    }
    filter.finish(&mut emit_filtered);
    emit_filtered(StreamEvent::Done);
    Ok(outcome)
}

/// Instalación silenciosa de Kitsune 1.0.0-0.8B en Kitsune Power: descarga el GGUF con
/// progreso y lo carga en memoria, de forma idempotente y serializada. Se lanza al elegir
/// el modelo local (también si se omitió la guía o si hay una API configurada).
pub async fn warm_up(on_progress: &mut (dyn FnMut(LocalProgress) + Send)) -> Result<(), LlmError> {
    if WARM_IN_FLIGHT.swap(true, Ordering::SeqCst) {
        return Ok(());
    }
    let _guard = WarmGuard;
    let cancel = Arc::new(AtomicBool::new(false));
    match ensure_model(&cancel, on_progress).await {
        Ok(_model) => {
            on_progress(LocalProgress {
                phase: LocalModelPhase::Ready,
                bytes: 0,
                total: 0,
                message: Some(format!(
                    "Kitsune Power listo · {} ({})",
                    current_model_label(),
                    device_label()
                )),
            });
            Ok(())
        }
        Err(err) => {
            if !matches!(err, LlmError::Cancelled) {
                on_progress(LocalProgress {
                    phase: LocalModelPhase::Error,
                    bytes: 0,
                    total: 0,
                    message: Some(clean_error(&err.to_string())),
                });
            }
            Err(err)
        }
    }
}

struct WarmGuard;

impl Drop for WarmGuard {
    fn drop(&mut self) {
        WARM_IN_FLIGHT.store(false, Ordering::SeqCst);
    }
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
    #[allow(dead_code)]
    reasoning_chars: usize,
    #[allow(dead_code)]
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

    #[allow(dead_code)]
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

    /// Procesa un delta de `reasoning_content` (pensamiento ya separado por proveedores).
    #[allow(dead_code)]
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

/// Repara JSON de tool_call con escapes defectuosos típicos de modelos pequeños
/// (por ejemplo rutas de Windows con `\` sin duplicar dentro de un string JSON).
fn reparar_json_tool(body: &str) -> Option<Value> {
    let body = body.trim();
    if let Ok(value) = serde_json::from_str::<Value>(body) {
        return Some(value);
    }
    let mut out = String::with_capacity(body.len() + 16);
    let mut chars = body.chars().peekable();
    let mut in_string = false;
    while let Some(ch) = chars.next() {
        if !in_string {
            if ch == '"' {
                in_string = true;
            }
            out.push(ch);
            continue;
        }
        match ch {
            '"' => {
                in_string = false;
                out.push(ch);
            }
            '\\' => match chars.peek().copied() {
                Some('"' | '\\' | '/' | 'b' | 'f' | 'n' | 'r' | 't' | 'u') => {
                    out.push('\\');
                    if let Some(next) = chars.next() {
                        out.push(next);
                    }
                }
                Some(_) => out.push_str("\\\\"),
                None => out.push_str("\\\\"),
            },
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    // Cierra cadenas/objetos/corchetes que el modelo dejó abiertos y descarta
    // caracteres basura fuera de cadenas (backticks, markdown suelto, etc.) antes
    // de emitir `</tool_call>` (p. ej. `{"name": ..., "arguments": {"command": "..."}`).
    let mut limpio = String::with_capacity(out.len() + 8);
    let mut abiertos: Vec<char> = Vec::new();
    let mut en_cadena = false;
    let mut escapado = false;
    for ch in out.chars() {
        if en_cadena {
            limpio.push(ch);
            if escapado {
                escapado = false;
            } else if ch == '\\' {
                escapado = true;
            } else if ch == '"' {
                en_cadena = false;
            }
            continue;
        }
        match ch {
            '"' => {
                en_cadena = true;
                limpio.push(ch);
            }
            '{' | '[' => {
                abiertos.push(ch);
                limpio.push(ch);
            }
            '}' => {
                if abiertos.last() == Some(&'{') {
                    abiertos.pop();
                }
                limpio.push(ch);
            }
            ']' => {
                if abiertos.last() == Some(&'[') {
                    abiertos.pop();
                }
                limpio.push(ch);
            }
            ':' | ',' | '-' | '+' | '.' => limpio.push(ch),
            c if c.is_whitespace() || c.is_ascii_alphanumeric() => limpio.push(c),
            _ => {}
        }
    }
    if en_cadena {
        if escapado {
            limpio.pop();
        }
        limpio.push('"');
    }
    for abierto in abiertos.iter().rev() {
        limpio.push(if *abierto == '{' { '}' } else { ']' });
    }
    serde_json::from_str::<Value>(&limpio).ok()
}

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
    /// En turnos sociales (saludos/agradecimientos) se descartan las tool calls para
    /// que el modelo local no dispare herramientas por un simple «hola».
    bloquear_herramientas: bool,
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
                    let end = after_open + rel_close + TOOL_CLOSE.len();
                    if self.bloquear_herramientas {
                        self.pending.drain(..end);
                        continue;
                    }
                    let body = self.pending[after_open..after_open + rel_close]
                        .trim()
                        .to_string();
                    let parsed = reparar_json_tool(&body);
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
        if self.bloquear_herramientas {
            if let Some(pos) = self.pending.find(TOOL_OPEN) {
                self.pending.truncate(pos);
            }
        }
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
    fn extractor_repara_tool_call_con_llaves_faltantes_y_rutas_windows() {
        // Casos reales de Kitsune 1.1.0: JSON sin llaves de cierre y/o con basura
        // (backtick) antes de `</tool_call>` y rutas de Windows sin escapar.
        let casos = [
            "<tool_call>{\"name\": \"exec_shell\", \"arguments\": {\"command\": \"powershell -NoBatchLine -Command \\\"if (Select-String -Path C:\\Users\\Obber\\.kitsune -Pattern \\\"kill\\\" -Quiet) { 'ok' } else { exit 1 }\\\"\"</tool_call>",
            "<tool_call>{\"name\": \"exec_shell\", \"arguments\": {\"command\": \"powershell -NoBatchMode -Command \\\"if (Select-String -Path c:\\\\Users\\\\Obber\\\\Kitsune -Pattern 'hellos' -Quiet) { 'ok' } else { exit 1 }\"`</tool_call>",
        ];
        for crudo in casos {
            let mut extractor = ToolTagExtractor::default();
            let mut eventos = Vec::new();
            let mut emit = |ev: StreamEvent| eventos.push(ev);
            extractor.push_text(crudo, &mut emit);
            extractor.finish(&mut emit);
            assert!(!textos(&eventos).contains("tool_call"));
            let delta = eventos.iter().find_map(|ev| match ev {
                StreamEvent::ToolCallDelta {
                    name,
                    arguments_delta,
                    ..
                } => Some((name.clone(), arguments_delta.clone())),
                _ => None,
            });
            let (name, args) = delta.expect("delta de herramienta reparado");
            assert_eq!(name.as_deref(), Some("exec_shell"));
            let parsed: Value = serde_json::from_str(&args).unwrap();
            assert!(parsed["command"].as_str().unwrap().len() > 20);
            assert!(!args.contains('`'));
        }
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
    fn detecta_saludos_y_charla_corta() {
        for texto in [
            "hola",
            "Hola, ¿qué tal?",
            "Buenos días",
            "gracias!",
            "¡Hasta luego!",
            "ok",
            "Hey Kitsune",
        ] {
            assert!(es_social_simple(texto), "debería ser social: {texto}");
        }
        for texto in [
            "Hola, responde solo OK",
            "Ejecuta el comando echo hola",
            "arregla el bug de main.rs",
            "",
        ] {
            assert!(!es_social_simple(texto), "no debería ser social: {texto}");
        }
    }

    #[test]
    fn extractor_bloqueado_descarta_tool_call_en_saludo() {
        let mut extractor = ToolTagExtractor::default();
        extractor.bloquear_herramientas = true;
        let mut eventos = Vec::new();
        let mut emit = |ev: StreamEvent| eventos.push(ev);
        extractor.push_text(
            "Hola <tool_call>{\"name\": \"web_search\", \"arguments\": {\"query\": \"x\"}}</tool_call> amigo",
            &mut emit,
        );
        extractor.finish(&mut emit);
        assert!(
            eventos
                .iter()
                .all(|ev| !matches!(ev, StreamEvent::ToolCallDelta { .. }))
        );
        let texto = textos(&eventos);
        assert!(texto.contains("Hola"));
        assert!(texto.contains("amigo"));
        assert!(!texto.contains("tool_call"));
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
