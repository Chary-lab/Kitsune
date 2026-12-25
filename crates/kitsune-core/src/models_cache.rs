//! Catálogo universal dinámico de modelos y metadatos de razonamiento.
//!
//! - Los modelos descubiertos vía `/models` (o `/v1/models`) se guardan en
//!   `KITSUNE_HOME/models_cache.json`, junto con metadatos de `models.dev`.
//! - Los overrides manuales de razonamiento se guardan por `provider:model_id`.
//! - Si un proveedor rechaza los parámetros de razonamiento con HTTP 400, el
//!   modelo se marca como no soportado en caché y la petición se reintenta sin
//!   razonamiento de forma transparente.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::providers::{normalize_provider_id, ThinkingEffort};
use crate::Paths;

/// Metadatos de un modelo concreto (descubiertos o enriquecidos).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ModelInfo {
    pub id: String,
    #[serde(default)]
    pub name: String,
    /// `Some(true/false)` si la API o models.dev lo indican; `None` = desconocido.
    #[serde(default)]
    pub reasoning: Option<bool>,
    /// `Some(true/false)` si el modelo acepta imágenes (visión); `None` = desconocido.
    #[serde(default)]
    pub vision: Option<bool>,
    #[serde(default)]
    pub efforts: Vec<String>,
    #[serde(default)]
    pub toggle: bool,
    #[serde(default)]
    pub source: String,
    /// Ventana de contexto en tokens publicada por la API o models.dev
    /// (`limit.context`, `context_length`, `max_model_len`…).
    #[serde(default)]
    pub context_window: Option<u64>,
}

impl ModelInfo {
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: String::new(),
            reasoning: None,
            vision: None,
            efforts: Vec::new(),
            toggle: false,
            source: "api".to_string(),
            context_window: None,
        }
    }
}

/// Catálogo cacheado de un proveedor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ProviderModels {
    #[serde(default)]
    pub models: Vec<ModelInfo>,
    #[serde(default)]
    pub fetched_at: u64,
    #[serde(default)]
    pub last_error: Option<String>,
}

/// Caché local completa (`models_cache.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ModelsCache {
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderModels>,
    /// Metadatos de `https://models.dev` indexados por `modelo` y `proveedor/modelo`.
    #[serde(default)]
    pub models_dev: BTreeMap<String, ModelInfo>,
    /// Override manual por `provider:model_id` (valor: `off|low|medium|high|xhigh|auto`).
    #[serde(default)]
    pub reasoning_overrides: BTreeMap<String, String>,
    /// Modelos que rechazaron parámetros de razonamiento (auto-fallback).
    #[serde(default)]
    pub unsupported_reasoning: BTreeSet<String>,
    #[serde(default)]
    pub models_dev_fetched_at: u64,
}

/// Soporte de razonamiento calculado para un modelo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReasoningSupport {
    pub known: bool,
    pub supported: bool,
    pub efforts: Vec<ThinkingEffort>,
    pub toggle: bool,
    pub override_effort: Option<ThinkingEffort>,
}

pub fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// Clave canónica `provider:model_id` usada por overrides y fallback.
pub fn model_key(provider: &str, model: &str) -> String {
    format!("{}:{}", normalize_provider_id(provider), model.trim())
}

static UNSUPPORTED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

fn unsupported_set() -> &'static Mutex<HashSet<String>> {
    UNSUPPORTED.get_or_init(|| Mutex::new(HashSet::new()))
}

/// ¿El modelo ya rechazó parámetros de razonamiento en esta sesión o caché?
pub fn is_reasoning_unsupported(provider: &str, model: &str) -> bool {
    let key = model_key(provider, model);
    if let Ok(guard) = unsupported_set().lock() {
        if guard.contains(&key) {
            return true;
        }
    }
    false
}

/// Precarga los modelos deshabilitados desde la caché persistente.
pub fn preload_unsupported(keys: impl IntoIterator<Item = String>) {
    if let Ok(mut guard) = unsupported_set().lock() {
        for key in keys {
            guard.insert(key);
        }
    }
}

/// Elimina la marca de no soportado (override manual del usuario).
pub fn clear_reasoning_unsupported(provider: &str, model: &str) {
    let key = model_key(provider, model);
    if let Ok(mut guard) = unsupported_set().lock() {
        guard.remove(&key);
    }
}

/// Marca un modelo como no soportado para razonamiento y persiste la caché.
pub fn mark_reasoning_unsupported(provider: &str, model: &str) {
    mark_reasoning_unsupported_at(provider, model, None);
}

/// Variante testeable que permite indicar un `Paths` concreto.
pub fn mark_reasoning_unsupported_at(provider: &str, model: &str, paths: Option<&Paths>) {
    let key = model_key(provider, model);
    if let Ok(mut guard) = unsupported_set().lock() {
        guard.insert(key.clone());
    }
    // Persistencia best-effort: nunca debe romper el turno en curso.
    let owned;
    let paths = match paths {
        Some(paths) => paths,
        None => {
            owned = Paths::from_env();
            &owned
        }
    };
    let mut cache = ModelsCache::load(paths);
    if cache.unsupported_reasoning.insert(key) {
        let _ = cache.save(paths);
    }
}

impl ModelsCache {
    pub fn cache_path(paths: &Paths) -> std::path::PathBuf {
        paths.models_cache_path()
    }

    pub fn load(paths: &Paths) -> Self {
        let mut cache = std::fs::read_to_string(Self::cache_path(paths))
            .ok()
            .and_then(|raw| serde_json::from_str::<Self>(&raw).ok())
            .unwrap_or_default();
        preload_unsupported(cache.unsupported_reasoning.iter().cloned());
        // Si el proceso marcó modelos como no soportados antes de cargar la
        // caché, se conservan ambos conjuntos.
        if let Ok(guard) = unsupported_set().lock() {
            for key in guard.iter() {
                cache.unsupported_reasoning.insert(key.clone());
            }
        }
        for provider in cache.providers.values_mut() {
            provider.models.sort_by(|a, b| a.id.cmp(&b.id));
            provider.models.dedup_by(|a, b| a.id == b.id);
        }
        cache
    }

    pub fn save(&self, paths: &Paths) -> std::io::Result<()> {
        std::fs::create_dir_all(&paths.home)?;
        let target = Self::cache_path(paths);
        let text = serde_json::to_string_pretty(self)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
        let temp = crate::providers::unique_temp_path(&target);
        if let Err(error) = std::fs::write(&temp, text.as_bytes()) {
            let _ = std::fs::remove_file(&temp);
            return Err(error);
        }
        if std::fs::rename(&temp, &target).is_err() {
            let fallback = std::fs::write(&target, text.as_bytes());
            let _ = std::fs::remove_file(&temp);
            fallback?;
        }
        Ok(())
    }

    /// Sustituye el catálogo de un proveedor por el resultado de `/models`,
    /// enriquecido con metadatos de `models.dev` y overrides manuales.
    pub fn set_provider_models(
        &mut self,
        provider: &str,
        mut models: Vec<ModelInfo>,
        error: Option<String>,
    ) {
        let id = normalize_provider_id(provider);
        let mut by_id: BTreeMap<String, ModelInfo> = BTreeMap::new();
        for model in models.drain(..) {
            if model.id.trim().is_empty() {
                continue;
            }
            let trimmed = model.id.trim().to_string();
            let entry = by_id.entry(trimmed.clone()).or_insert_with(|| ModelInfo {
                id: trimmed.clone(),
                ..ModelInfo::default()
            });
            if !model.name.trim().is_empty() {
                entry.name = model.name.trim().to_string();
            }
            if model.reasoning.is_some() {
                entry.reasoning = model.reasoning;
            }
            if model.vision.is_some() {
                entry.vision = model.vision;
            }
            if !model.efforts.is_empty() {
                entry.efforts = model.efforts.clone();
            }
            if model.toggle {
                entry.toggle = true;
            }
            if model.context_window.is_some() {
                entry.context_window = model.context_window;
            }
            if !model.source.trim().is_empty() {
                entry.source = model.source.clone();
            }
            // Enriquecer con models.dev si no fue reportado por la API.
            if let Some(meta) = self.lookup_models_dev(id, &trimmed) {
                if entry.reasoning.is_none() {
                    entry.reasoning = meta.reasoning;
                }
                if entry.vision.is_none() {
                    entry.vision = meta.vision;
                }
                if entry.efforts.is_empty() {
                    entry.efforts = meta.efforts.clone();
                }
                if !meta.toggle {
                    entry.toggle = meta.toggle;
                }
                if entry.context_window.is_none() {
                    entry.context_window = meta.context_window;
                }
                if entry.name.is_empty() && !meta.name.is_empty() {
                    entry.name = meta.name.clone();
                }
            }
        }
        let models: Vec<ModelInfo> = by_id.into_values().collect();
        self.providers.insert(
            id.to_string(),
            ProviderModels {
                models,
                fetched_at: now_epoch_secs(),
                last_error: error,
            },
        );
    }

    pub fn models_for(&self, provider: &str) -> Vec<ModelInfo> {
        let id = normalize_provider_id(provider);
        self.providers
            .get(id)
            .map(|entry| entry.models.clone())
            .unwrap_or_default()
    }

    pub fn model_ids_for(&self, provider: &str) -> Vec<String> {
        self.models_for(provider)
            .into_iter()
            .map(|model| model.id)
            .collect()
    }

    pub fn add_manual_model(
        &mut self,
        provider: &str,
        model: &str,
        effort: Option<ThinkingEffort>,
    ) {
        let id = normalize_provider_id(provider);
        let model = model.trim();
        if model.is_empty() {
            return;
        }
        let entry = self.providers.entry(id.to_string()).or_default();
        if !entry.models.iter().any(|item| item.id == model) {
            entry.models.push(ModelInfo {
                id: model.to_string(),
                name: String::new(),
                reasoning: None,
                vision: None,
                efforts: Vec::new(),
                toggle: false,
                source: "manual".to_string(),
                context_window: None,
            });
            entry.models.sort_by(|a, b| a.id.cmp(&b.id));
        }
        if let Some(effort) = effort {
            self.set_reasoning_override(id, model, Some(effort));
        }
    }

    pub fn lookup_models_dev(&self, provider: &str, model: &str) -> Option<&ModelInfo> {
        let id = normalize_provider_id(provider);
        let key = format!("{id}/{model}");
        self.models_dev
            .get(&key)
            .or_else(|| self.models_dev.get(model))
            .or_else(|| {
                let lower = model.to_ascii_lowercase();
                self.models_dev
                    .get(&format!("{id}/{lower}"))
                    .or_else(|| self.models_dev.get(&lower))
            })
    }

    /// Ventana de contexto (tokens) publicada para el modelo: primero los
    /// metadatos de la API (`/models`) y luego models.dev. `None` si ninguna
    /// fuente la publica.
    pub fn context_window(&self, provider: &str, model: &str) -> Option<u64> {
        let id = normalize_provider_id(provider);
        let api = self
            .providers
            .get(id)
            .and_then(|entry| {
                entry
                    .models
                    .iter()
                    .find(|item| item.id == model || item.id.eq_ignore_ascii_case(model.trim()))
            })
            .and_then(|item| item.context_window);
        if api.is_some() {
            return api;
        }
        self.lookup_models_dev(id, model)
            .and_then(|item| item.context_window)
    }

    /// Fusiona metadatos globales de models.dev.
    pub fn set_models_dev(&mut self, entries: Vec<(String, ModelInfo)>) {
        if entries.is_empty() {
            return;
        }
        for (key, info) in entries {
            if key.trim().is_empty() {
                continue;
            }
            self.models_dev.insert(key, info);
        }
        self.models_dev_fetched_at = now_epoch_secs();
    }

    pub fn set_reasoning_override(
        &mut self,
        provider: &str,
        model: &str,
        effort: Option<ThinkingEffort>,
    ) {
        let key = model_key(provider, model);
        match effort {
            Some(effort) => {
                if effort != ThinkingEffort::Off {
                    self.unsupported_reasoning.remove(&key);
                    clear_reasoning_unsupported(provider, model);
                }
                self.reasoning_overrides
                    .insert(key, effort.as_str().to_string());
            }
            None => {
                self.reasoning_overrides.remove(&key);
            }
        }
    }

    /// ¿El modelo acepta imágenes? Devuelve `None` si no hay metadatos ni
    /// pista reconocible en el nombre; `Some(true/false)` si se sabe.
    pub fn vision_supported(&self, provider: &str, model: &str) -> Option<bool> {
        let id = normalize_provider_id(provider);
        let api = self
            .providers
            .get(id)
            .and_then(|entry| entry.models.iter().find(|item| item.id == model))
            .and_then(|item| item.vision);
        if api.is_some() {
            return api;
        }
        if let Some(meta) = self
            .lookup_models_dev(id, model)
            .and_then(|item| item.vision)
        {
            return Some(meta);
        }
        guess_vision_model(model)
    }

    /// Igual que `vision_supported`, pero resuelto a booleano para la UI.
    pub fn model_supports_vision(&self, provider: &str, model: &str) -> bool {
        self.vision_supported(provider, model).unwrap_or(false)
    }

    pub fn reasoning_override(&self, provider: &str, model: &str) -> Option<ThinkingEffort> {
        let key = model_key(provider, model);
        self.reasoning_overrides
            .get(&key)
            .filter(|value| value.as_str() != "auto")
            .map(|value| ThinkingEffort::parse(value))
    }

    /// Calcula el soporte de razonamiento de un modelo combinando la API, el
    /// catálogo models.dev y el override manual guardado.
    pub fn reasoning_support(&self, provider: &str, model: &str) -> ReasoningSupport {
        let id = normalize_provider_id(provider);
        let api_info = self
            .providers
            .get(id)
            .and_then(|entry| entry.models.iter().find(|item| item.id == model));
        let dev_info = self.lookup_models_dev(id, model);
        let reasoning_flag = api_info
            .and_then(|info| info.reasoning)
            .or_else(|| dev_info.and_then(|info| info.reasoning));
        let mut raw_efforts: Vec<String> = api_info
            .map(|info| info.efforts.clone())
            .filter(|items| !items.is_empty())
            .or_else(|| dev_info.map(|info| info.efforts.clone()))
            .unwrap_or_default();
        let explicit_efforts = !raw_efforts.is_empty();
        if raw_efforts.is_empty() {
            raw_efforts = vec!["low".into(), "medium".into(), "high".into()];
        }
        let mut efforts: Vec<ThinkingEffort> = Vec::new();
        for item in &raw_efforts {
            let effort = ThinkingEffort::parse(item);
            if effort != ThinkingEffort::Off && !efforts.contains(&effort) {
                efforts.push(effort);
            }
        }
        let toggle = api_info.map(|info| info.toggle).unwrap_or(false)
            || dev_info.map(|info| info.toggle).unwrap_or(false);
        let override_effort = self.reasoning_override(id, model);
        let unsupported = self.unsupported_reasoning.contains(&model_key(id, model))
            || is_reasoning_unsupported(id, model);
        let known = reasoning_flag.is_some() || explicit_efforts || unsupported;
        let supported = !unsupported && reasoning_flag.unwrap_or(true);
        ReasoningSupport {
            known,
            supported,
            efforts,
            toggle,
            override_effort,
        }
    }

    /// Esfuerzo efectivo para construir el proveedor: override por modelo,
    /// luego el global del store; nunca razona si está marcado no soportado.
    pub fn effective_thinking(
        &self,
        provider: &str,
        model: &str,
        global: ThinkingEffort,
    ) -> ThinkingEffort {
        // Un override manual explícito del usuario siempre gana (incluso si la
        // API había rechazado antes el parámetro, el usuario puede forzarlo).
        if let Some(override_effort) = self.reasoning_override(provider, model) {
            return override_effort;
        }
        let key = model_key(provider, model);
        if self.unsupported_reasoning.contains(&key) || is_reasoning_unsupported(provider, model) {
            return ThinkingEffort::Off;
        }
        let support = self.reasoning_support(provider, model);
        if !support.supported {
            return ThinkingEffort::Off;
        }
        global
    }
}

fn value_bool(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(flag) => Some(*flag),
        Value::String(text) => match text.trim().to_ascii_lowercase().as_str() {
            "true" | "yes" | "1" | "enabled" | "supported" => Some(true),
            "false" | "no" | "0" | "disabled" | "unsupported" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn extract_efforts(value: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let candidates = [
        value.get("reasoning_effort_levels"),
        value.get("reasoning_efforts"),
        value.get("efforts"),
        value.pointer("/capabilities/reasoning/effort"),
        value.pointer("/capabilities/reasoning/efforts"),
    ];
    for candidate in candidates.into_iter().flatten() {
        let items: Vec<String> = match candidate {
            Value::Array(array) => array
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect(),
            Value::String(text) => text
                .split(',')
                .map(|item| item.trim().to_string())
                .filter(|item| !item.is_empty())
                .collect(),
            _ => Vec::new(),
        };
        for item in items {
            let normalized = item.trim().to_ascii_lowercase();
            if normalized.is_empty() || normalized == "default" {
                continue;
            }
            if !out.iter().any(|existing| existing == &normalized) {
                out.push(normalized);
            }
        }
    }
    out
}

fn detect_reasoning(value: &Value) -> Option<bool> {
    for key in [
        "reasoning",
        "thinking",
        "supports_reasoning",
        "reasoning_supported",
        "supports_thinking",
    ] {
        if let Some(field) = value.get(key) {
            if let Some(flag) = value_bool(field) {
                return Some(flag);
            }
        }
    }
    if let Some(flag) = value
        .pointer("/capabilities/reasoning/supported")
        .and_then(value_bool)
    {
        return Some(flag);
    }
    if let Some(params) = value
        .get("supported_parameters")
        .or_else(|| value.get("parameters"))
        .and_then(|field| field.as_array())
    {
        let supports = params.iter().filter_map(|item| item.as_str()).any(|param| {
            matches!(
                param.to_ascii_lowercase().as_str(),
                "reasoning"
                    | "reasoning_effort"
                    | "reasoning_summary"
                    | "include_reasoning"
                    | "thinking"
            )
        });
        if supports {
            return Some(true);
        }
    }
    if let Some(tags) = value.get("tags").and_then(|field| field.as_array()) {
        let supports = tags.iter().filter_map(|item| item.as_str()).any(|tag| {
            let tag = tag.to_ascii_lowercase();
            tag.contains("reason") || tag.contains("think")
        });
        if supports {
            return Some(true);
        }
    }
    None
}

/// Pista heurística de visión cuando la API y models.dev no traen el dato.
/// Solo devuelve `Some(true)` para familias claramente multimodales.
pub fn guess_vision_model(model: &str) -> Option<bool> {
    let lower = model.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    let positive = [
        "vision",
        "-vl",
        "vl-",
        "_vl",
        "multimodal",
        "-omni",
        "gpt-4o",
        "gpt-4.1",
        "gpt-4.5",
        "gpt-4-turbo",
        "gpt-5",
        "chatgpt-4o",
        "claude-3",
        "claude-4",
        "claude-sonnet",
        "claude-opus",
        "claude-haiku",
        "gemini",
        "llava",
        "pixtral",
        "minicpm-v",
        "glm-4v",
        "glm-4.1v",
        "glm-4.5v",
        "qwen2-vl",
        "qwen2.5-vl",
        "qwen3-vl",
        "qwen-vl",
        "internvl",
        "molmo",
        "idefics",
        "kosmos",
        "phi-3.5-vision",
        "phi-4-multimodal",
        "gemma-3",
        "granite-vision",
        "kimi-vl",
        "step-1v",
        "yi-vl",
        "deepseek-vl",
        "ovis",
        "cogvlm",
        "llama-3.2-11b-vision",
        "llama-3.2-90b-vision",
        "llama-4",
        "o1",
        "o3",
        "o4-mini",
        "maverick",
        "scout",
    ];
    if positive.iter().any(|needle| lower.contains(needle)) {
        return Some(true);
    }
    None
}

fn detect_vision(value: &Value) -> Option<bool> {
    for key in [
        "vision",
        "supports_vision",
        "image_input",
        "image_support",
        "multimodal",
    ] {
        if let Some(field) = value.get(key) {
            if let Some(flag) = value_bool(field) {
                return Some(flag);
            }
        }
    }
    for pointer in [
        "/capabilities/vision",
        "/capabilities/image_input",
        "/capabilities/vision/supported",
        "/capabilities/input/image",
    ] {
        if let Some(field) = value.pointer(pointer) {
            if let Some(flag) = value_bool(field) {
                return Some(flag);
            }
        }
    }
    let modality_lists = [
        value.pointer("/modalities/input"),
        value.get("input_modalities"),
        value.pointer("/architecture/input_modalities"),
        value.pointer("/architecture/modalities/input"),
    ];
    let mut seen_any = false;
    for list in modality_lists.into_iter().flatten() {
        if let Some(items) = list.as_array() {
            seen_any = true;
            if items
                .iter()
                .filter_map(|item| item.as_str())
                .any(|item| item.trim().eq_ignore_ascii_case("image"))
            {
                return Some(true);
            }
        }
    }
    if seen_any {
        return Some(false);
    }
    if let Some(caps) = value.get("capabilities").and_then(|field| field.as_array()) {
        if caps.iter().filter_map(|item| item.as_str()).any(|cap| {
            matches!(
                cap.trim().to_ascii_lowercase().as_str(),
                "vision" | "image" | "image_input"
            )
        }) {
            return Some(true);
        }
    }
    None
}

fn positive_token_count(value: Option<&Value>) -> Option<u64> {
    let count = match value? {
        Value::Number(number) => number
            .as_u64()
            .or_else(|| number.as_f64().map(|value| value as u64))?,
        Value::String(text) => text.trim().parse::<u64>().ok()?,
        _ => return None,
    };
    if count >= 256 {
        Some(count)
    } else {
        None
    }
}

/// Extrae la ventana de contexto (tokens) de metadatos de API o models.dev.
/// Soporta `limit.context` (models.dev), `context_length` (OpenRouter),
/// `context_window`, `max_context_length`, `max_input_tokens` y `max_model_len`.
pub fn extract_context_window(value: &Value) -> Option<u64> {
    const POINTERS: &[&str] = &[
        "/limit/context",
        "/limits/context",
        "/context_length",
        "/context_window",
        "/max_context_length",
        "/max_context_tokens",
        "/max_input_tokens",
        "/input_token_limit",
        "/max_model_len",
        "/context_size",
        "/top_provider/context_length",
        "/meta/context_length",
    ];
    POINTERS
        .iter()
        .find_map(|pointer| positive_token_count(value.pointer(pointer)))
}

/// Heurística por familia de modelo cuando ni la API ni models.dev publican la
/// ventana de contexto.
pub fn guess_context_window(model: &str) -> Option<u64> {
    let lower = model.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    let has = |needle: &str| lower.contains(needle);
    if has("gemini") {
        return Some(1_000_000);
    }
    if has("claude") {
        return Some(200_000);
    }
    if has("nemotron-3.5") || has("nemotron 3.5") {
        return Some(1_000_000);
    }
    if has("nemotron") || has("nvidia") {
        return Some(128_000);
    }
    if has("gpt-4.1") {
        return Some(1_000_000);
    }
    if has("gpt-4o") || has("gpt-4-turbo") || has("gpt-4") || has("gpt-3.5") {
        return Some(128_000);
    }
    if lower.starts_with("o1")
        || lower.starts_with("o3")
        || lower.starts_with("o4")
        || has("/o1")
        || has("/o3")
        || has("/o4")
    {
        return Some(200_000);
    }
    if has("deepseek")
        || has("qwen")
        || has("llama")
        || has("mistral")
        || has("mixtral")
        || has("kimi")
        || has("moonshot")
        || has("glm")
        || has("grok")
        || has("minimax")
        || has("step-")
    {
        return Some(128_000);
    }
    None
}

fn detect_toggle(value: &Value) -> bool {
    value
        .pointer("/capabilities/reasoning/toggle")
        .and_then(value_bool)
        .unwrap_or(false)
        || value
            .get("reasoning_toggle")
            .and_then(value_bool)
            .unwrap_or(false)
}

fn model_info_from_value(
    value: &Value,
    fallback_id: Option<&str>,
    source: &str,
) -> Option<ModelInfo> {
    if let Some(text) = value.as_str() {
        let id = text.trim();
        if id.is_empty() {
            return None;
        }
        return Some(ModelInfo {
            id: id.to_string(),
            source: source.to_string(),
            ..ModelInfo::default()
        });
    }
    let id = fallback_id
        .map(|fallback| fallback.trim().to_string())
        .filter(|fallback| !fallback.is_empty())
        .or_else(|| {
            value
                .get("id")
                .or_else(|| value.get("model"))
                .or_else(|| value.get("slug"))
                .or_else(|| value.get("name"))
                .and_then(|field| field.as_str())
                .map(str::to_string)
        })?;
    let id = id.trim();
    if id.is_empty() {
        return None;
    }
    let name = value
        .get("display_name")
        .or_else(|| value.get("name"))
        .and_then(|field| field.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let mut efforts = extract_efforts(value);
    if efforts.is_empty()
        && value
            .get("supported_parameters")
            .and_then(|field| field.as_array())
            .map(|items| {
                items
                    .iter()
                    .any(|item| item.as_str() == Some("reasoning_effort"))
            })
            .unwrap_or(false)
    {
        efforts = vec!["low".into(), "medium".into(), "high".into()];
    }
    Some(ModelInfo {
        id: id.to_string(),
        name,
        reasoning: detect_reasoning(value),
        vision: detect_vision(value),
        efforts,
        toggle: detect_toggle(value),
        source: source.to_string(),
        context_window: extract_context_window(value),
    })
}

/// Extrae modelos con metadatos desde una respuesta `/models` (OpenAI,
/// Anthropic, OpenRouter, Ollama, LM Studio, gateways propietarios…).
pub fn parse_models_detailed(value: &Value, provider: &str) -> Vec<ModelInfo> {
    let id = normalize_provider_id(provider);
    let mut out: Vec<ModelInfo> = Vec::new();
    let mut push = |info: ModelInfo| {
        if info.id.is_empty() {
            return;
        }
        if let Some(existing) = out.iter_mut().find(|item| item.id == info.id) {
            if existing.name.is_empty() && !info.name.is_empty() {
                existing.name = info.name;
            }
            if existing.reasoning.is_none() {
                existing.reasoning = info.reasoning;
            }
            if existing.vision.is_none() {
                existing.vision = info.vision;
            }
            if existing.efforts.is_empty() {
                existing.efforts = info.efforts;
            }
            if existing.context_window.is_none() {
                existing.context_window = info.context_window;
            }
            existing.toggle = existing.toggle || info.toggle;
        } else {
            out.push(info);
        }
    };
    // Ollama nativo: { models: [{ name, details, capabilities }] }
    if let Some(array) = value.get("models").and_then(|field| field.as_array()) {
        for item in array {
            if let Some(mut info) = model_info_from_value(item, None, "api") {
                let caps = item.get("capabilities").and_then(|field| field.as_array());
                if info.reasoning.is_none() {
                    if let Some(caps) = caps {
                        if caps.iter().any(|cap| cap.as_str() == Some("thinking")) {
                            info.reasoning = Some(true);
                        }
                    }
                }
                push(info);
            }
        }
    }
    // OpenAI / OpenRouter / Anthropic / LM Studio: { data: [...] }
    if let Some(array) = value.get("data").and_then(|field| field.as_array()) {
        for item in array {
            if let Some(info) = model_info_from_value(item, None, "api") {
                push(info);
            }
        }
    }
    // Algunos gateways devuelven { models: { "id": {...} } }
    if let Some(map) = value.get("models").and_then(|field| field.as_object()) {
        for (key, item) in map {
            if let Some(info) = model_info_from_value(item, Some(key.as_str()), "api") {
                push(info);
            }
        }
    }
    // Lista simple.
    if let Some(array) = value.as_array() {
        for item in array {
            if let Some(info) = model_info_from_value(item, None, "api") {
                push(info);
            }
        }
    }
    // LM Studio: { models: [{ key, ... }] } ya cubierto; si no hay nada,
    // probar claves habituales.
    for key in ["items", "results"] {
        if let Some(array) = value.get(key).and_then(|field| field.as_array()) {
            for item in array {
                if let Some(info) = model_info_from_value(item, None, "api") {
                    push(info);
                }
            }
        }
    }
    let _ = id;
    out
}

/// Parsea el catálogo global `https://models.dev/api.json` en entradas
/// `(clave, ModelInfo)` con claves por `modelo` y `proveedor/modelo`.
pub fn parse_models_dev(value: &Value) -> Vec<(String, ModelInfo)> {
    let mut out: Vec<(String, ModelInfo)> = Vec::new();
    let Some(root) = value.as_object() else {
        return out;
    };
    // Estructura habitual: { "<provider>": { "models": { "<model>": {...} } } }
    let mut visit_provider = |provider_id: &str, provider_value: &Value| {
        if let Some(models) = provider_value.get("models") {
            match models {
                Value::Object(map) => {
                    for (model_id, info_value) in map {
                        if let Some(mut info) =
                            model_info_from_value(info_value, Some(model_id.as_str()), "models.dev")
                        {
                            let key = format!("{provider_id}/{}", model_id.trim());
                            if let Some(existing) = out.iter_mut().find(|(k, _)| k == &key) {
                                *existing = (key.clone(), info.clone());
                            } else {
                                out.push((key, info.clone()));
                            }
                            // También indexar por id desnudo si no colisiona.
                            if !out.iter().any(|(k, _)| k == model_id) {
                                info.source = "models.dev".into();
                                out.push((model_id.clone(), info));
                            }
                        }
                    }
                }
                Value::Array(array) => {
                    for info_value in array {
                        if let Some(info) = model_info_from_value(info_value, None, "models.dev") {
                            let key = format!("{provider_id}/{}", info.id);
                            out.push((key, info.clone()));
                            if !out.iter().any(|(k, _)| k == &info.id) {
                                out.push((info.id.clone(), info));
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    };
    if let Some(providers) = root.get("providers").and_then(|v| v.as_object()) {
        for (provider_id, provider_value) in providers {
            visit_provider(provider_id, provider_value);
        }
    } else {
        for (provider_id, provider_value) in root {
            visit_provider(provider_id, provider_value);
        }
    }
    out
}

/// Descarga el catálogo `modelos.dev` (best-effort, sin bloquear la UI).
pub fn fetch_models_dev() -> Result<Vec<(String, ModelInfo)>, String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|error| format!("No se pudo crear el cliente HTTP: {error}"))?;
    let response = client
        .get("https://models.dev/api.json")
        .send()
        .map_err(|error| format!("models.dev no responde: {error}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "models.dev respondió HTTP {}",
            response.status().as_u16()
        ));
    }
    let value: Value = response
        .json()
        .map_err(|error| format!("models.dev JSON inválido: {error}"))?;
    Ok(parse_models_dev(&value))
}

/// Lista de modelos en texto plano (un id por línea, habitual en gateways
/// mínimos); ignora líneas de JSON y vacías.
fn parse_plain_text_models(body: &str) -> Vec<ModelInfo> {
    let mut out: Vec<ModelInfo> = Vec::new();
    for line in body.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('{') || line.starts_with('[') {
            continue;
        }
        let id = line.trim_start_matches("- ").trim();
        if id.is_empty() || out.iter().any(|item| item.id == id) {
            continue;
        }
        out.push(ModelInfo {
            id: id.to_string(),
            source: "api".to_string(),
            ..ModelInfo::default()
        });
    }
    out
}

/// Sincroniza el catálogo de un proveedor: consulta `/models`, enriquece con
/// `models.dev` cacheado y guarda `models_cache.json`. Devuelve los modelos.
pub fn sync_provider_models(
    paths: &Paths,
    provider: &str,
    base_url: &str,
    api_key: &str,
) -> Result<Vec<ModelInfo>, String> {
    let id = normalize_provider_id(provider);
    let mut cache = ModelsCache::load(paths);
    let base = base_url.trim().trim_end_matches('/');
    if base.is_empty() {
        let message = "Base URL vacía: configura el endpoint del proveedor".to_string();
        cache.set_provider_models(id, Vec::new(), Some(message.clone()));
        let _ = cache.save(paths);
        return Err(message);
    }
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|error| format!("No se pudo crear el cliente HTTP: {error}"))?;
    let candidates: Vec<String> = if id == "anthropic" {
        vec![
            format!("{base}/v1/models?limit=1000"),
            format!("{base}/models"),
        ]
    } else if base.ends_with("/v1") {
        vec![format!("{base}/models")]
    } else {
        vec![format!("{base}/v1/models"), format!("{base}/models")]
    };
    let mut last_error = String::new();
    for url in &candidates {
        let mut request = client.get(url);
        request = if id == "anthropic" {
            request
                .header("x-api-key", api_key)
                .header("anthropic-version", "2023-06-01")
        } else if !api_key.trim().is_empty() {
            request.bearer_auth(api_key)
        } else {
            request
        };
        let response = match request.send() {
            Ok(response) => response,
            Err(error) => {
                last_error = format!("{url}: {error}");
                continue;
            }
        };
        let status = response.status();
        let body = response.text().unwrap_or_default();
        if !status.is_success() {
            let snippet: String = body.chars().take(160).collect();
            last_error = format!("HTTP {} en {url}: {}", status.as_u16(), snippet.trim());
            if status.as_u16() == 404 {
                continue;
            }
            break;
        }
        let mut models = match serde_json::from_str::<Value>(&body) {
            Ok(value) => parse_models_detailed(&value, id),
            Err(error) => {
                let text_models = parse_plain_text_models(&body);
                if text_models.is_empty() {
                    last_error = format!("Respuesta inválida de {url}: {error}");
                    continue;
                }
                text_models
            }
        };
        if models.is_empty() && !body.trim().is_empty() {
            // Algunos gateways devuelven texto plano con un modelo por línea.
            models = parse_plain_text_models(&body);
        }
        if models.is_empty() {
            last_error = "El endpoint respondió sin modelos disponibles".to_string();
            continue;
        }
        cache.set_provider_models(id, models, None);
        let _ = cache.save(paths);
        return Ok(cache.models_for(id));
    }
    cache.set_provider_models(id, Vec::new(), Some(last_error.clone()));
    let _ = cache.save(paths);
    Err(last_error)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_paths(tag: &str) -> Paths {
        let mut root = std::env::temp_dir();
        root.push(format!(
            "kitsune-cache-{tag}-{}-{}",
            std::process::id(),
            now_epoch_secs()
        ));
        Paths::from_home(root)
    }

    #[test]
    fn extrae_ventana_de_contexto_de_api_y_models_dev() {
        use serde_json::json;
        assert_eq!(
            extract_context_window(&json!({"limit": {"context": 1048576}})),
            Some(1_048_576)
        );
        assert_eq!(
            extract_context_window(&json!({"context_length": 128000})),
            Some(128_000)
        );
        assert_eq!(
            extract_context_window(&json!({"max_model_len": "65536"})),
            Some(65_536)
        );
        assert_eq!(
            extract_context_window(&json!({"top_provider": {"context_length": 200000}})),
            Some(200_000)
        );
        assert_eq!(extract_context_window(&json!({"id": "x"})), None);

        let api = parse_models_detailed(
            &json!({"data": [{"id": "nvidia/nemotron-3.5-super-vl-120b-a12b", "context_length": 1048576}]}),
            "nvidia",
        );
        assert_eq!(api[0].context_window, Some(1_048_576));

        let dev = parse_models_dev(&json!({
            "nvidia": {"models": {
                "nvidia/nemotron-3.5-super-vl-120b-a12b": {
                    "id": "nvidia/nemotron-3.5-super-vl-120b-a12b",
                    "limit": {"context": 1048576, "output": 131072}
                },
                "otro": {"id": "otro", "limit": {"context": 8192}}
            }}
        }));
        let mut cache = ModelsCache::default();
        cache.set_models_dev(dev);
        assert_eq!(
            cache.context_window("nvidia", "nvidia/nemotron-3.5-super-vl-120b-a12b"),
            Some(1_048_576)
        );
        assert_eq!(cache.context_window("nvidia", "otro"), Some(8192));
        assert_eq!(cache.context_window("nvidia", "desconocido"), None);

        assert_eq!(guess_context_window("claude-sonnet-4"), Some(200_000));
        assert_eq!(
            guess_context_window("nvidia/nemotron-3.5-super-vl-120b-a12b"),
            Some(1_000_000)
        );
        assert_eq!(guess_context_window("gemini-2.5-flash"), Some(1_000_000));
        assert_eq!(guess_context_window("modelo-raro"), None);
    }

    #[test]
    fn parsea_metadatos_de_models_y_reasoning() {
        let value = serde_json::json!({
            "data": [
                {
                    "id": "deepseek/deepseek-r1",
                    "name": "DeepSeek R1",
                    "supported_parameters": ["reasoning", "reasoning_effort"],
                    "reasoning_effort_levels": ["low", "high"]
                },
                { "id": "gpt-4o-mini", "reasoning": false },
                { "id": "misterioso" }
            ]
        });
        let models = parse_models_detailed(&value, "openrouter");
        assert_eq!(models.len(), 3);
        let reasoning = models
            .iter()
            .find(|m| m.id == "deepseek/deepseek-r1")
            .unwrap();
        assert_eq!(reasoning.reasoning, Some(true));
        assert_eq!(reasoning.efforts, vec!["low", "high"]);

        let vision_value = serde_json::json!({
            "data": [
                { "id": "vision-model", "modalities": {"input": ["text", "image"]} },
                { "id": "text-only", "modalities": {"input": ["text"]} },
                { "id": "arch-vision", "architecture": {"input_modalities": ["text", "image"]} }
            ]
        });
        let parsed = parse_models_detailed(&vision_value, "openai");
        let vision_model = parsed
            .iter()
            .find(|item| item.id == "vision-model")
            .unwrap();
        assert_eq!(vision_model.vision, Some(true));
        let text_only = parsed.iter().find(|item| item.id == "text-only").unwrap();
        assert_eq!(text_only.vision, Some(false));
        let arch_vision = parsed.iter().find(|item| item.id == "arch-vision").unwrap();
        assert_eq!(arch_vision.vision, Some(true));
        assert_eq!(
            guess_vision_model("nvidia/nemotron-3.5-super-vl-120b-a12b"),
            Some(true)
        );
        assert_eq!(
            guess_vision_model("nvidia/nemotron-3.5-lightning-30b-a3b"),
            None
        );
        let cache = ModelsCache::default();
        assert!(cache.model_supports_vision("nvidia", "nvidia/nemotron-3.5-super-vl-120b-a12b"));
        assert!(!cache.model_supports_vision("nvidia", "nvidia/nemotron-3.5-lightning-30b-a3b"));
        let plain = models.iter().find(|m| m.id == "gpt-4o-mini").unwrap();
        assert_eq!(plain.reasoning, Some(false));
        let unknown = models.iter().find(|m| m.id == "misterioso").unwrap();
        assert_eq!(unknown.reasoning, None);
    }

    #[test]
    fn extrae_catalogo_models_dev() {
        let value = serde_json::json!({
            "openai": {
                "models": {
                    "gpt-5": { "id": "gpt-5", "name": "GPT-5", "reasoning": true, "reasoning_efforts": ["low","medium","high"] }
                }
            }
        });
        let entries = parse_models_dev(&value);
        assert!(entries
            .iter()
            .any(|(key, info)| key == "openai/gpt-5" && info.reasoning == Some(true)));
        assert!(entries.iter().any(|(key, _)| key == "gpt-5"));
    }

    #[test]
    fn cache_persiste_modelos_overrides_y_unsupported() {
        let paths = temp_paths("persist");
        let mut cache = ModelsCache::load(&paths);
        cache.set_provider_models(
            "openrouter",
            vec![
                ModelInfo {
                    id: "qwen/qwen3-coder".into(),
                    reasoning: Some(true),
                    ..ModelInfo::default()
                },
                ModelInfo {
                    id: "glm/glm-4.6".into(),
                    reasoning: Some(true),
                    ..ModelInfo::default()
                },
            ],
            None,
        );
        cache.set_reasoning_override("openrouter", "glm/glm-4.6", Some(ThinkingEffort::High));
        cache.add_manual_model("openrouter", "modelo-futuro-2027", None);
        cache.save(&paths).unwrap();
        assert!(paths.models_cache_path().is_file());
        let loaded = ModelsCache::load(&paths);
        assert_eq!(loaded.model_ids_for("openrouter").len(), 3);
        assert_eq!(
            loaded
                .reasoning_support("openrouter", "glm/glm-4.6")
                .override_effort,
            Some(ThinkingEffort::High)
        );
        assert_eq!(
            loaded.effective_thinking("openrouter", "glm/glm-4.6", ThinkingEffort::Low),
            ThinkingEffort::High
        );
        assert_eq!(
            loaded.effective_thinking("openrouter", "qwen/qwen3-coder", ThinkingEffort::Low),
            ThinkingEffort::Low
        );
        let _ = std::fs::remove_dir_all(&paths.home);
    }

    #[test]
    fn auto_fallback_marca_no_soportado() {
        let paths = temp_paths("fallback");
        mark_reasoning_unsupported_at("nvidia", "modelo-x", Some(&paths));
        assert!(is_reasoning_unsupported("nvidia", "modelo-x"));
        let cache = ModelsCache::load(&paths);
        let support = cache.reasoning_support("nvidia", "modelo-x");
        assert!(support.known);
        assert!(!support.supported);
        assert_eq!(
            cache.effective_thinking("nvidia", "modelo-x", ThinkingEffort::High),
            ThinkingEffort::Off
        );
        let mut manual = ModelsCache::load(&paths);
        manual.set_reasoning_override("nvidia", "modelo-x", Some(ThinkingEffort::High));
        assert_eq!(
            manual.effective_thinking("nvidia", "modelo-x", ThinkingEffort::Off),
            ThinkingEffort::High
        );
        let _ = std::fs::remove_dir_all(&paths.home);
    }

    #[test]
    fn models_dev_usa_la_clave_del_mapa_si_falta_id() {
        let value = serde_json::json!({
            "anthropic": {
                "models": {
                    "claude-sonnet-4": {
                        "name": "Claude Sonnet 4",
                        "limit": {"context": 200000}
                    }
                }
            }
        });
        let entries = parse_models_dev(&value);
        let (_, info) = entries
            .iter()
            .find(|(key, _)| key == "anthropic/claude-sonnet-4")
            .expect("clave proveedor/modelo");
        assert_eq!(info.id, "claude-sonnet-4");
        assert_eq!(info.name, "Claude Sonnet 4");
        assert_eq!(info.context_window, Some(200_000));
        assert!(entries.iter().any(|(key, _)| key == "claude-sonnet-4"));
    }

    #[test]
    fn parsea_lista_de_modelos_en_texto_plano() {
        let models = parse_plain_text_models(
            "\nmodelo-a\n- modelo-b\nmodelo-a\n[ignorar]\n{\"json\": true}\n",
        );
        let ids: Vec<&str> = models.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(ids, vec!["modelo-a", "modelo-b"]);
    }

    #[test]
    fn sync_acepta_respuesta_en_texto_plano() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut request = [0u8; 2048];
                let _ = stream.read(&mut request);
                let body = "modelo-a\nmodelo-b\n";
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        let paths = temp_paths("sync-text");
        let models = sync_provider_models(&paths, "ollama", &format!("http://{addr}/v1"), "")
            .expect("debe aceptar texto plano");
        let ids: Vec<String> = models.into_iter().map(|item| item.id).collect();
        assert_eq!(ids, vec!["modelo-a".to_string(), "modelo-b".to_string()]);
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&paths.home);
    }
}
