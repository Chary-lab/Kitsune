//! Caché local de metadatos de modelos (ventana de contexto, salida máxima,
//! precios, razonamiento y visión) procedente de models.dev.
//!
//! El archivo `state_dir/models_cache.json` tiene la forma:
//! ```json
//! {
//!   "models_dev": {
//!     "openai/gpt-4o-mini": { "context_window": 128000, "reasoning": false, "vision": true }
//!   }
//! }
//! ```
//! También se acepta directamente el JSON crudo de `https://models.dev/api.json`
//! al cargarlo o parsearlo. La sincronización (`load_or_refresh`) descarga el
//! catálogo como mucho una vez cada 24 h y lo guarda de forma atómica; si la
//! red falla se conserva la caché previa. La carga es best-effort: si el
//! archivo no existe o está corrupto la caché queda vacía y el descubrimiento
//! mantiene la ventana como desconocida (0). No se inventan ventanas de
//! contexto: solo se usan datos publicados.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

/// Catálogo público de models.dev con límites, precios y capacidades.
pub const MODELS_DEV_URL: &str = "https://models.dev/api.json";

/// Nombre del archivo de caché dentro de `state_dir`.
const CACHE_FILE_NAME: &str = "models_cache.json";

/// Antigüedad máxima de la caché antes de volver a consultar models.dev.
const CACHE_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// Serializa los refrescos concurrentes entre proveedores: solo una tarea
/// descarga el catálogo y el resto reutiliza la caché recién guardada.
static REFRESH_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

/// Metadatos cacheados de un modelo. Todos los campos son opcionales: `None`
/// significa que la fuente no publicó el dato.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CachedModelInfo {
    pub context_window: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_per_m: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_per_m: Option<f64>,
    pub reasoning: Option<bool>,
    pub vision: Option<bool>,
    /// El modelo acepta vídeo en la entrada.
    #[serde(default)]
    pub video: Option<bool>,
    /// Niveles de esfuerzo de razonamiento (`low`, `medium`, `high`, …).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasoning_efforts: Vec<String>,
    /// El modelo soporta llamadas a herramientas (function calling).
    #[serde(default)]
    pub tool_call: Option<bool>,
}

impl CachedModelInfo {
    /// `true` si la entrada contiene al menos un dato útil.
    fn has_any(&self) -> bool {
        self.context_window.is_some()
            || self.max_output.is_some()
            || self.input_per_m.is_some()
            || self.output_per_m.is_some()
            || self.reasoning.is_some()
            || self.vision.is_some()
            || self.video.is_some()
            || !self.reasoning_efforts.is_empty()
            || self.tool_call.is_some()
    }
}

/// Normaliza una lista de esfuerzos de razonamiento: recorta, pasa a minúsculas,
/// ignora vacíos y elimina duplicados preservando el orden de aparición.
fn normalize_reasoning_efforts(items: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in items {
        let normalized = item.trim().to_ascii_lowercase();
        if !normalized.is_empty() && !out.contains(&normalized) {
            out.push(normalized);
        }
    }
    out
}

/// Extrae los esfuerzos de razonamiento de un campo `reasoning_options` de
/// models.dev: objetos con `"type": "effort"` y `"values": ["low", ...]`.
fn parse_reasoning_options(options: Option<&serde_json::Value>) -> Vec<String> {
    let Some(options) = options.and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut efforts: Vec<String> = Vec::new();
    for option in options {
        let Some(obj) = option.as_object() else {
            continue;
        };
        let is_effort = obj
            .get("type")
            .and_then(|v| v.as_str())
            .is_some_and(|kind| kind.eq_ignore_ascii_case("effort"));
        if !is_effort {
            continue;
        }
        let Some(values) = obj.get("values").and_then(|v| v.as_array()) else {
            continue;
        };
        let parsed = values
            .iter()
            .filter_map(|value| value.as_str().map(|s| s.to_string()));
        for effort in normalize_reasoning_efforts(parsed) {
            if !efforts.contains(&effort) {
                efforts.push(effort);
            }
        }
    }
    efforts
}

/// Lee un campo `reasoning_efforts` (array de strings) del formato de caché.
fn parse_reasoning_efforts_field(value: Option<&serde_json::Value>) -> Vec<String> {
    let Some(values) = value.and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let parsed = values
        .iter()
        .filter_map(|value| value.as_str().map(|s| s.to_string()));
    normalize_reasoning_efforts(parsed)
}

/// Caché en memoria de metadatos de modelos indexada por `"proveedor/modelo"`
/// o por `"modelo"` (clave sin proveedor).
#[derive(Clone, Debug, Default)]
pub struct ModelsDevCache {
    entries: BTreeMap<String, CachedModelInfo>,
}

fn cache_path(state_dir: &Path) -> PathBuf {
    state_dir.join(CACHE_FILE_NAME)
}

/// Cliente HTTP compartido para sincronizar la caché de models.dev.
/// Sin timeout global: cada petición aplica su propio límite de 8 s.
fn http_client() -> &'static reqwest::Client {
    static HTTP: OnceLock<reqwest::Client> = OnceLock::new();
    HTTP.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .user_agent("Kitsune/0.1 (GPUI; Blood harness)")
            .tcp_nodelay(true)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    })
}

/// `true` si `models_cache.json` existe y su fecha de modificación es de las
/// últimas 24 h. Una fecha futura (reloj ajustado) también se considera fresca.
fn cache_is_fresh(state_dir: &Path) -> bool {
    let path = cache_path(state_dir);
    let Ok(modified) = std::fs::metadata(&path).and_then(|meta| meta.modified()) else {
        return false;
    };
    match SystemTime::now().duration_since(modified) {
        Ok(age) => age < CACHE_TTL,
        Err(_) => true,
    }
}

impl ModelsDevCache {
    /// Carga `state_dir/models_cache.json`. Ausente, ilegible o corrupto => vacía.
    pub fn load(state_dir: &Path) -> Self {
        let path = cache_path(state_dir);
        match std::fs::read_to_string(&path) {
            Ok(json) => Self::from_json_str(&json),
            Err(_) => Self::default(),
        }
    }

    /// Guarda la caché de forma atómica en `state_dir/models_cache.json`
    /// (directorio creado si falta, archivo temporal + rename) y restringe sus
    /// permisos al usuario actual (best-effort).
    pub fn save(&self, state_dir: &Path) -> Result<(), String> {
        #[derive(Serialize)]
        struct CacheFile<'a> {
            models_dev: &'a BTreeMap<String, CachedModelInfo>,
        }

        std::fs::create_dir_all(state_dir)
            .map_err(|e| format!("no se pudo crear {}: {e}", state_dir.display()))?;
        let json = serde_json::to_string_pretty(&CacheFile {
            models_dev: &self.entries,
        })
        .map_err(|e| format!("no se pudo serializar {CACHE_FILE_NAME}: {e}"))?;
        let path = cache_path(state_dir);
        let tmp = state_dir.join(format!("{CACHE_FILE_NAME}.tmp-{}", std::process::id()));
        if let Err(e) = std::fs::write(&tmp, json) {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("no se pudo escribir {}: {e}", tmp.display()));
        }
        if let Err(e) = std::fs::rename(&tmp, &path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("no se pudo guardar {}: {e}", path.display()));
        }
        crate::preferences_store::restrict_permissions(&path);
        Ok(())
    }

    /// Parsea el JSON de la caché (`{"models_dev": {"clave": {...}}}`) o, si no
    /// tiene la raíz `models_dev`, el JSON crudo de la API de models.dev.
    /// Las entradas malformadas o sin ningún campo útil se ignoran sin
    /// invalidar el resto de la caché.
    pub fn from_json_str(json: &str) -> Self {
        let Ok(root) = serde_json::from_str::<serde_json::Value>(json) else {
            return Self::default();
        };
        if let Some(dev) = root.get("models_dev") {
            let Some(map) = dev.as_object() else {
                return Self::default();
            };
            let mut entries = BTreeMap::new();
            for (key, value) in map {
                let Some(obj) = value.as_object() else {
                    continue;
                };
                let info = CachedModelInfo {
                    context_window: obj
                        .get("context_window")
                        .and_then(|v| v.as_u64())
                        .filter(|n| *n > 0),
                    max_output: obj
                        .get("max_output")
                        .and_then(|v| v.as_u64())
                        .filter(|n| *n > 0)
                        .map(|n| n.min(u32::MAX as u64) as u32),
                    input_per_m: obj
                        .get("input_per_m")
                        .and_then(|v| v.as_f64())
                        .filter(|p| p.is_finite() && *p > 0.0),
                    output_per_m: obj
                        .get("output_per_m")
                        .and_then(|v| v.as_f64())
                        .filter(|p| p.is_finite() && *p > 0.0),
                    reasoning: obj.get("reasoning").and_then(|v| v.as_bool()),
                    vision: obj.get("vision").and_then(|v| v.as_bool()),
                    video: obj.get("video").and_then(|v| v.as_bool()),
                    reasoning_efforts: parse_reasoning_efforts_field(obj.get("reasoning_efforts")),
                    tool_call: obj.get("tool_call").and_then(|v| v.as_bool()),
                };
                if !info.has_any() {
                    continue;
                }
                entries.insert(key.clone(), info);
            }
            return Self { entries };
        }
        Self::from_models_dev_value(&root)
    }

    /// Parsea el JSON crudo de `https://models.dev/api.json`:
    /// `proveedor -> { "models": { modelo -> { "limit": {"context", "output"},
    /// "cost": {"input", "output"}, "reasoning", "modalities": {"input": [...]},
    /// "attachment" } } }`. Cada entrada se indexa como `"proveedor/modelo"`.
    pub fn from_models_dev_api(json: &str) -> Self {
        let Ok(root) = serde_json::from_str::<serde_json::Value>(json) else {
            return Self::default();
        };
        Self::from_models_dev_value(&root)
    }

    fn from_models_dev_value(root: &serde_json::Value) -> Self {
        let Some(providers) = root.as_object() else {
            return Self::default();
        };
        let mut entries = BTreeMap::new();
        for (provider_id, provider) in providers {
            if provider_id.trim().is_empty() {
                continue;
            }
            let Some(models) = provider.get("models").and_then(|v| v.as_object()) else {
                continue;
            };
            for (model_id, model) in models {
                if model_id.trim().is_empty() {
                    continue;
                }
                let Some(obj) = model.as_object() else {
                    continue;
                };
                let limit = obj.get("limit");
                let context_window = limit
                    .and_then(|v| v.get("context"))
                    .and_then(|v| v.as_u64())
                    .filter(|n| *n > 0);
                let max_output = limit
                    .and_then(|v| v.get("output"))
                    .and_then(|v| v.as_u64())
                    .filter(|n| *n > 0)
                    .map(|n| n.clamp(512, 131_072) as u32);
                // models.dev expresa el coste en USD por 1M de tokens. Un 0 se
                // guarda como ausente para no pisar el precio del proveedor.
                let cost = obj.get("cost");
                let input_per_m = cost
                    .and_then(|v| v.get("input"))
                    .and_then(|v| v.as_f64())
                    .filter(|p| p.is_finite() && *p > 0.0);
                let output_per_m = cost
                    .and_then(|v| v.get("output"))
                    .and_then(|v| v.as_f64())
                    .filter(|p| p.is_finite() && *p > 0.0);
                let reasoning = obj.get("reasoning").and_then(|v| v.as_bool());
                let modalities_input = obj
                    .get("modalities")
                    .and_then(|v| v.get("input"))
                    .and_then(|v| v.as_array());
                let vision = match modalities_input {
                    Some(inputs) => Some(
                        inputs
                            .iter()
                            .any(|m| m.as_str().is_some_and(|s| s.eq_ignore_ascii_case("image"))),
                    ),
                    None => obj.get("attachment").and_then(|v| v.as_bool()),
                };
                // Vídeo solo se deduce de `modalities.input`; sin `modalities`
                // queda desconocido (`None`) en vez de inferirse de `attachment`.
                let video = modalities_input.map(|inputs| {
                    inputs
                        .iter()
                        .any(|m| m.as_str().is_some_and(|s| s.eq_ignore_ascii_case("video")))
                });
                let reasoning_efforts = parse_reasoning_options(obj.get("reasoning_options"));
                let tool_call = obj.get("tool_call").and_then(|v| v.as_bool());
                let info = CachedModelInfo {
                    context_window,
                    max_output,
                    input_per_m,
                    output_per_m,
                    reasoning,
                    vision,
                    video,
                    reasoning_efforts,
                    tool_call,
                };
                if !info.has_any() {
                    continue;
                }
                entries.insert(format!("{provider_id}/{model_id}"), info);
            }
        }
        Self { entries }
    }

    /// Carga la caché local y, si falta o tiene más de 24 h, la refresca desde
    /// `https://models.dev/api.json`. Ante cualquier fallo de red o formato
    /// devuelve la caché previa (posiblemente vacía) sin propagar error.
    /// Los refrescos concurrentes se serializan: solo uno descarga y guarda.
    pub async fn load_or_refresh(state_dir: &Path) -> Self {
        let cached = Self::load(state_dir);
        if !cached.is_empty() && cache_is_fresh(state_dir) {
            return cached;
        }
        let lock = REFRESH_LOCK.get_or_init(|| tokio::sync::Mutex::new(()));
        let _guard = lock.lock().await;
        // Otra tarea pudo refrescar mientras esperábamos el lock.
        let existing = Self::load(state_dir);
        if !existing.is_empty() && cache_is_fresh(state_dir) {
            return existing;
        }
        if let Some(refreshed) = fetch_models_dev().await {
            let _ = refreshed.save(state_dir);
            return refreshed;
        }
        existing
    }

    /// Busca metadatos para un modelo de un proveedor identificado por su
    /// variable de entorno. Con proveedor conocido prueba, en orden:
    /// `"{provider}/{model_id}"`, `"{model_id}"`, y ambas variantes en minúsculas.
    /// Sin proveedor conocido prueba `"{model_id}"` y su minúscula.
    pub fn lookup(&self, env: &str, model_id: &str) -> Option<&CachedModelInfo> {
        let model = model_id.trim();
        if model.is_empty() {
            return None;
        }
        let lower_model = model.to_ascii_lowercase();
        if let Some(provider) = provider_id_for_env(env) {
            let candidates = [
                format!("{provider}/{model}"),
                model.to_string(),
                format!("{}/{lower_model}", provider.to_ascii_lowercase()),
                lower_model.clone(),
            ];
            for key in candidates {
                if let Some(info) = self.entries.get(&key) {
                    return Some(info);
                }
            }
            return None;
        }
        for key in [model.to_string(), lower_model] {
            if let Some(info) = self.entries.get(&key) {
                return Some(info);
            }
        }
        None
    }

    /// Ventana de contexto publicada para el modelo, si la caché la conoce.
    #[allow(dead_code)]
    pub fn context_window(&self, env: &str, model_id: &str) -> Option<u64> {
        self.lookup(env, model_id)
            .and_then(|info| info.context_window)
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }
}

/// Descarga y parsea el catálogo público de models.dev con timeout de 8 s.
async fn fetch_models_dev() -> Option<ModelsDevCache> {
    let response = http_client()
        .get(MODELS_DEV_URL)
        .timeout(Duration::from_secs(8))
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let text = response.text().await.ok()?;
    let cache = ModelsDevCache::from_models_dev_api(&text);
    if cache.is_empty() { None } else { Some(cache) }
}

/// Identificador del proveedor en models.dev a partir de la variable de entorno
/// de su API key. `KITSUNE_API_KEY` (endpoint propio) y variables desconocidas
/// no tienen proveedor asociado.
pub fn provider_id_for_env(env: &str) -> Option<&'static str> {
    match env.trim() {
        "OPENAI_API_KEY" => Some("openai"),
        "ANTHROPIC_API_KEY" => Some("anthropic"),
        "NVIDIA_API_KEY" => Some("nvidia"),
        "OPENROUTER_API_KEY" => Some("openrouter"),
        "OPENCODE_API_KEY" => Some("opencode"),
        "OPENCODE_GO_API_KEY" => Some("opencode-go"),
        "GROQ_API_KEY" => Some("groq"),
        "DEEPSEEK_API_KEY" => Some("deepseek"),
        "MISTRAL_API_KEY" => Some("mistral"),
        "XAI_API_KEY" => Some("xai"),
        "TOGETHER_API_KEY" => Some("together"),
        "FIREWORKS_API_KEY" => Some("fireworks"),
        "KITSUNE_API_KEY" => None,
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{
        "models_dev": {
            "openai/gpt-4o-mini": {"context_window": 128000, "reasoning": false, "vision": true, "video": true, "reasoning_efforts": ["low", "medium", "high"], "tool_call": true},
            "deepseek/deepseek-chat": {"context_window": 131072},
            "deepseek/deepseek-reasoner": {"reasoning": true, "reasoning_efforts": ["Low", "high", "low"], "tool_call": true},
            "openrouter/anthropic/claude-sonnet-4.5": {"context_window": 1000000, "vision": true},
            "ModeloSinProveedor": {"context_window": 64000},
            "modelolocal": {"context_window": 32000},
            "groq/llama-3.3-70b-versatile": {"context_window": 131072}
        }
    }"#;

    const MODELS_DEV_API_SAMPLE: &str = r#"{
        "openai": {
            "id": "openai",
            "models": {
                "gpt-4o-mini": {
                    "id": "gpt-4o-mini",
                    "reasoning": false,
                    "tool_call": true,
                    "attachment": true,
                    "modalities": {"input": ["text", "image", "video"], "output": ["text"]},
                    "limit": {"context": 128000, "output": 16384},
                    "cost": {"input": 0.15, "output": 0.6, "cache_read": 0.075}
                },
                "o3-mini": {
                    "id": "o3-mini",
                    "reasoning": true,
                    "tool_call": true,
                    "reasoning_options": [
                        {"type": "effort", "values": ["low", "medium", "high"]},
                        {"type": "budget_tokens", "values": ["ignorar"]}
                    ],
                    "limit": {"context": 200000},
                    "cost": {"input": 1.1, "output": 4.4}
                },
                "gpt-image-1": {
                    "modalities": {"input": ["text", "image"], "output": ["image"]},
                    "limit": {"output": 100000}
                },
                "entrada-vacia": {"name": "Sin datos"}
            }
        },
        "anthropic": {
            "models": {
                "claude-sonnet-4-5": {
                    "reasoning": true,
                    "tool_call": true,
                    "reasoning_options": [
                        {"type": "effort", "values": ["low", "high"]}
                    ],
                    "modalities": {"input": ["text", "image"], "output": ["text"]},
                    "limit": {"context": 1000000, "output": 64000},
                    "cost": {"input": 3, "output": 15}
                },
                "claude-sin-modalities": {
                    "attachment": true,
                    "limit": {"context": 200000}
                }
            }
        },
        "nvidia": {
            "models": {
                "nvidia/llama-3.3-70b": {
                    "reasoning": false,
                    "modalities": {"input": ["text"], "output": ["text"]},
                    "limit": {"context": 131072, "output": 100},
                    "cost": {"input": 0, "output": 0}
                }
            }
        },
        "proveedor-sin-modelos": {"id": "x"},
        "proveedor-roto": {"models": []}
    }"#;

    fn temp_state_dir(tag: &str) -> std::path::PathBuf {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "kitsune-models-cache-{tag}-{}-{stamp}",
            std::process::id()
        ))
    }

    #[test]
    fn parsea_json_y_consulta_con_proveedor() {
        let cache = ModelsDevCache::from_json_str(SAMPLE);
        assert_eq!(cache.len(), 7);
        assert!(!cache.is_empty());

        let info = cache
            .lookup("OPENAI_API_KEY", "gpt-4o-mini")
            .expect("openai");
        assert_eq!(info.context_window, Some(128_000));
        assert_eq!(info.reasoning, Some(false));
        assert_eq!(info.vision, Some(true));
        assert_eq!(info.video, Some(true));
        assert_eq!(info.max_output, None);
        assert_eq!(info.input_per_m, None);
        assert_eq!(info.output_per_m, None);
        assert_eq!(info.reasoning_efforts, vec!["low", "medium", "high"]);
        assert_eq!(info.tool_call, Some(true));
        assert_eq!(
            cache.context_window("OPENAI_API_KEY", "gpt-4o-mini"),
            Some(128_000)
        );

        // Clave con barra adicional en el id (OpenRouter: "anthropic/claude-sonnet-4.5").
        assert_eq!(
            cache.context_window("OPENROUTER_API_KEY", "anthropic/claude-sonnet-4.5"),
            Some(1_000_000)
        );
        // Sin context_window publicado no se inventa nada.
        assert_eq!(
            cache.context_window("DEEPSEEK_API_KEY", "deepseek-reasoner"),
            None
        );
        assert_eq!(
            cache
                .lookup("DEEPSEEK_API_KEY", "deepseek-reasoner")
                .and_then(|i| i.reasoning),
            Some(true)
        );
        let reasoner = cache
            .lookup("DEEPSEEK_API_KEY", "deepseek-reasoner")
            .expect("deepseek-reasoner");
        // Minúsculas y deduplicación preservando el orden.
        assert_eq!(reasoner.reasoning_efforts, vec!["low", "high"]);
        assert_eq!(reasoner.tool_call, Some(true));
    }

    #[test]
    fn lookup_prueba_minusculas_y_claves_sin_proveedor() {
        let cache = ModelsDevCache::from_json_str(SAMPLE);
        // El id en mayúsculas/mixtas cae a la variante en minúsculas de la clave.
        assert_eq!(
            cache.context_window("OPENAI_API_KEY", "GPT-4O-MINI"),
            Some(128_000)
        );
        // Proveedor sin entrada para el modelo pero con clave sin proveedor.
        assert_eq!(
            cache.context_window("GROQ_API_KEY", "ModeloSinProveedor"),
            Some(64_000)
        );
        // Endpoint propio (provider None): solo prueba id y minúscula.
        assert_eq!(
            cache.context_window("KITSUNE_API_KEY", "ModeloLocal"),
            Some(32_000)
        );
        assert_eq!(
            cache.context_window("ENV_DESCONOCIDA", "ModeloSinProveedor"),
            Some(64_000)
        );
        // Un id inexistente no devuelve nada.
        assert!(cache.lookup("OPENAI_API_KEY", "no-existe").is_none());
        assert!(cache.lookup("OPENAI_API_KEY", "   ").is_none());
    }

    #[test]
    fn json_corrupto_o_sin_models_dev_devuelve_cache_vacia() {
        assert!(ModelsDevCache::from_json_str("no es json").is_empty());
        assert!(ModelsDevCache::from_json_str("{}").is_empty());
        assert!(ModelsDevCache::from_json_str(r#"{"models_dev": []}"#).is_empty());
        assert_eq!(ModelsDevCache::from_json_str("null").len(), 0);
        assert_eq!(ModelsDevCache::from_json_str("[]").len(), 0);
        // Entradas sin campos útiles se descartan.
        let cache = ModelsDevCache::from_json_str(
            r#"{"models_dev": {"openai/vacio": {}, "openai/malo": 42, "openai/ok": {"context_window": 32000}}}"#,
        );
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.context_window("OPENAI_API_KEY", "ok"), Some(32_000));
    }

    #[test]
    fn parsea_cache_con_salida_y_precios_opcionales() {
        let cache = ModelsDevCache::from_json_str(
            r#"{"models_dev": {
                "openai/gpt-4o-mini": {"context_window": 128000, "max_output": 16384, "input_per_m": 0.15, "output_per_m": 0.6, "reasoning": false, "vision": true, "video": true, "reasoning_efforts": ["Low", "High", "low"], "tool_call": true},
                "openai/solo-precio": {"input_per_m": 1.25},
                "openai/solo-salida": {"max_output": 4096},
                "openai/ceros": {"max_output": 0, "input_per_m": 0.0, "output_per_m": -1.0}
            }}"#,
        );
        assert_eq!(cache.len(), 3);
        let mini = cache
            .lookup("OPENAI_API_KEY", "gpt-4o-mini")
            .expect("openai");
        assert_eq!(mini.context_window, Some(128_000));
        assert_eq!(mini.max_output, Some(16_384));
        assert_eq!(mini.input_per_m, Some(0.15));
        assert_eq!(mini.output_per_m, Some(0.6));
        assert_eq!(mini.reasoning, Some(false));
        assert_eq!(mini.vision, Some(true));
        assert_eq!(mini.video, Some(true));
        assert_eq!(mini.reasoning_efforts, vec!["low", "high"]);
        assert_eq!(mini.tool_call, Some(true));
        let price = cache
            .lookup("OPENAI_API_KEY", "solo-precio")
            .expect("precio");
        assert_eq!(price.input_per_m, Some(1.25));
        assert_eq!(price.output_per_m, None);
        let out = cache
            .lookup("OPENAI_API_KEY", "solo-salida")
            .expect("salida");
        assert_eq!(out.max_output, Some(4096));
        assert!(cache.lookup("OPENAI_API_KEY", "ceros").is_none());
    }

    #[test]
    fn parsea_api_cruda_de_models_dev() {
        let cache = ModelsDevCache::from_models_dev_api(MODELS_DEV_API_SAMPLE);
        // openai: gpt-4o-mini, o3-mini, gpt-image-1; anthropic: 2; nvidia: 1.
        assert_eq!(cache.len(), 6);

        let mini = cache
            .lookup("OPENAI_API_KEY", "gpt-4o-mini")
            .expect("gpt-4o-mini");
        assert_eq!(mini.context_window, Some(128_000));
        assert_eq!(mini.max_output, Some(16_384));
        assert_eq!(mini.input_per_m, Some(0.15));
        assert_eq!(mini.output_per_m, Some(0.6));
        assert_eq!(mini.reasoning, Some(false));
        assert_eq!(mini.vision, Some(true));
        assert_eq!(mini.video, Some(true));
        assert!(mini.reasoning_efforts.is_empty());
        assert_eq!(mini.tool_call, Some(true));

        let o3 = cache.lookup("OPENAI_API_KEY", "o3-mini").expect("o3-mini");
        assert_eq!(o3.context_window, Some(200_000));
        assert_eq!(o3.max_output, None);
        assert_eq!(o3.input_per_m, Some(1.1));
        assert_eq!(o3.output_per_m, Some(4.4));
        assert_eq!(o3.reasoning, Some(true));
        assert_eq!(o3.vision, None);
        assert_eq!(o3.video, None, "sin modalities el vídeo queda desconocido");
        assert_eq!(o3.reasoning_efforts, vec!["low", "medium", "high"]);
        assert_eq!(o3.tool_call, Some(true));

        let image = cache
            .lookup("OPENAI_API_KEY", "gpt-image-1")
            .expect("gpt-image-1");
        assert_eq!(image.context_window, None);
        assert_eq!(image.max_output, Some(100_000));
        assert_eq!(image.input_per_m, None);
        assert_eq!(image.output_per_m, None);
        assert_eq!(image.reasoning, None);
        assert_eq!(image.vision, Some(true));
        assert_eq!(image.video, Some(false));
        assert_eq!(image.tool_call, None);
        assert!(cache.lookup("OPENAI_API_KEY", "entrada-vacia").is_none());

        let claude = cache
            .lookup("ANTHROPIC_API_KEY", "claude-sonnet-4-5")
            .expect("claude");
        assert_eq!(claude.context_window, Some(1_000_000));
        assert_eq!(claude.max_output, Some(64_000));
        assert_eq!(claude.input_per_m, Some(3.0));
        assert_eq!(claude.output_per_m, Some(15.0));
        assert_eq!(claude.reasoning, Some(true));
        assert_eq!(claude.vision, Some(true));
        assert_eq!(claude.video, Some(false));
        assert_eq!(claude.reasoning_efforts, vec!["low", "high"]);
        assert_eq!(claude.tool_call, Some(true));

        // Sin `modalities`, cae a `attachment` para visión.
        let attach = cache
            .lookup("ANTHROPIC_API_KEY", "claude-sin-modalities")
            .expect("attach");
        assert_eq!(attach.context_window, Some(200_000));
        assert_eq!(attach.vision, Some(true));
        assert_eq!(attach.video, None);
        assert!(attach.reasoning_efforts.is_empty());
        assert_eq!(attach.tool_call, None);

        // Salida mínima 512, precios 0 descartados, sin imagen => visión false.
        let nv = cache
            .lookup("NVIDIA_API_KEY", "nvidia/llama-3.3-70b")
            .expect("nvidia");
        assert_eq!(nv.context_window, Some(131_072));
        assert_eq!(nv.max_output, Some(512));
        assert_eq!(nv.input_per_m, None);
        assert_eq!(nv.output_per_m, None);
        assert_eq!(nv.reasoning, Some(false));
        assert_eq!(nv.vision, Some(false));
        assert_eq!(nv.video, Some(false));
    }

    #[test]
    fn from_json_str_detecta_api_cruda_o_formato_cache() {
        let raw = ModelsDevCache::from_json_str(MODELS_DEV_API_SAMPLE);
        assert_eq!(raw.len(), 6);
        assert_eq!(
            raw.context_window("ANTHROPIC_API_KEY", "claude-sonnet-4-5"),
            Some(1_000_000)
        );
        assert_eq!(
            raw.lookup("OPENAI_API_KEY", "gpt-4o-mini")
                .and_then(|i| i.max_output),
            Some(16_384)
        );

        let wrapped = ModelsDevCache::from_json_str(SAMPLE);
        assert_eq!(wrapped.len(), 7);
        assert_eq!(
            wrapped.context_window("OPENAI_API_KEY", "gpt-4o-mini"),
            Some(128_000)
        );
    }

    #[test]
    fn load_lee_archivo_y_tolera_ausencia_o_corrupcion() {
        let dir = temp_state_dir("load");
        let _ = std::fs::remove_dir_all(&dir);
        // Directorio inexistente => vacía.
        assert!(ModelsDevCache::load(&dir).is_empty());

        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(dir.join("models_cache.json"), SAMPLE);
        let cache = ModelsDevCache::load(&dir);
        assert_eq!(
            cache.context_window("DEEPSEEK_API_KEY", "deepseek-chat"),
            Some(131_072)
        );

        // También se acepta el JSON crudo de la API guardado directamente.
        let _ = std::fs::write(dir.join("models_cache.json"), MODELS_DEV_API_SAMPLE);
        let cache = ModelsDevCache::load(&dir);
        assert_eq!(cache.len(), 6);

        let _ = std::fs::write(dir.join("models_cache.json"), "{corrupto");
        assert!(ModelsDevCache::load(&dir).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_y_load_hacen_roundtrip_y_limpian_temporales() {
        let dir = temp_state_dir("save");
        let _ = std::fs::remove_dir_all(&dir);
        let cache = ModelsDevCache::from_models_dev_api(MODELS_DEV_API_SAMPLE);

        cache.save(&dir).expect("guardar caché");
        let loaded = ModelsDevCache::load(&dir);
        assert_eq!(loaded.len(), cache.len());
        for id in ["gpt-4o-mini", "o3-mini", "gpt-image-1"] {
            assert_eq!(
                loaded.lookup("OPENAI_API_KEY", id),
                cache.lookup("OPENAI_API_KEY", id),
                "roundtrip de {id}"
            );
        }
        assert_eq!(
            loaded.lookup("ANTHROPIC_API_KEY", "claude-sonnet-4-5"),
            cache.lookup("ANTHROPIC_API_KEY", "claude-sonnet-4-5")
        );

        // El archivo usa la raíz `models_dev` y no deja temporales atrás.
        let text = std::fs::read_to_string(dir.join("models_cache.json")).unwrap_or_default();
        let value: serde_json::Value =
            serde_json::from_str(&text).unwrap_or(serde_json::Value::Null);
        assert!(
            value
                .get("models_dev")
                .and_then(|v| v.as_object())
                .is_some()
        );
        let leftovers = std::fs::read_dir(&dir)
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
                    .count()
            })
            .unwrap_or(0);
        assert_eq!(leftovers, 0);

        // Guardar en un directorio aún inexistente lo crea.
        let nested = dir.join("sub").join("estado");
        cache.save(&nested).expect("guardar en directorio nuevo");
        assert_eq!(ModelsDevCache::load(&nested).len(), cache.len());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn load_or_refresh_reutiliza_cache_reciente_sin_red() {
        let dir = temp_state_dir("refresh");
        let _ = std::fs::remove_dir_all(&dir);
        let cache = ModelsDevCache::from_models_dev_api(MODELS_DEV_API_SAMPLE);
        cache.save(&dir).expect("guardar caché");

        // La caché recién escrita es fresca: no debe intentar descargar nada.
        let loaded = ModelsDevCache::load_or_refresh(&dir).await;
        assert_eq!(loaded.len(), cache.len());
        assert!(loaded.lookup("OPENAI_API_KEY", "gpt-4o-mini").is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn provider_id_por_variable_de_entorno() {
        for (env, expected) in [
            ("OPENAI_API_KEY", Some("openai")),
            ("ANTHROPIC_API_KEY", Some("anthropic")),
            ("NVIDIA_API_KEY", Some("nvidia")),
            ("OPENROUTER_API_KEY", Some("openrouter")),
            ("OPENCODE_API_KEY", Some("opencode")),
            ("OPENCODE_GO_API_KEY", Some("opencode-go")),
            ("GROQ_API_KEY", Some("groq")),
            ("DEEPSEEK_API_KEY", Some("deepseek")),
            ("MISTRAL_API_KEY", Some("mistral")),
            ("XAI_API_KEY", Some("xai")),
            ("TOGETHER_API_KEY", Some("together")),
            ("FIREWORKS_API_KEY", Some("fireworks")),
            ("KITSUNE_API_KEY", None),
            ("OTRA_API_KEY", None),
        ] {
            assert_eq!(provider_id_for_env(env), expected, "env {env}");
        }
    }
}
