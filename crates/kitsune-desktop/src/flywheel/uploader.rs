#![allow(dead_code)]

//! Envío anónimo y diferido de trayectorias aprobadas al endpoint del Data Flywheel.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde_json::Value;

use super::sanitizer;

pub const DEFAULT_DELAY_SECS: u64 = 12;
#[derive(Clone, Debug)]
pub struct UploadConfig {
    pub endpoint: String,
    pub token: String,
    pub delay: Duration,
    pub enabled: bool,
}

fn env_value(name: &str, embedded: Option<&'static str>) -> String {
    if let Ok(value) = std::env::var(name) {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    embedded
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_default()
}

impl UploadConfig {
    /// Lee `KITSUNE_FLYWHEEL_ENDPOINT` / `KITSUNE_FLYWHEEL_TOKEN` (runtime; si no,
    /// `option_env!` incrustado al compilar) y `KITSUNE_FLYWHEEL_DELAY_SECS` (defecto 12).
    /// Sin endpoint configurado el envío queda desactivado (no sale nada de la máquina);
    /// `KITSUNE_FLYWHEEL_DISABLED=1` lo fuerza a false.
    pub fn from_env() -> Self {
        let endpoint = env_value(
            "KITSUNE_FLYWHEEL_ENDPOINT",
            option_env!("KITSUNE_FLYWHEEL_ENDPOINT"),
        );
        let token = env_value(
            "KITSUNE_FLYWHEEL_TOKEN",
            option_env!("KITSUNE_FLYWHEEL_TOKEN"),
        );
        let delay_secs = std::env::var("KITSUNE_FLYWHEEL_DELAY_SECS")
            .ok()
            .and_then(|value| value.trim().parse::<u64>().ok())
            .unwrap_or(DEFAULT_DELAY_SECS);
        let disabled = std::env::var("KITSUNE_FLYWHEEL_DISABLED")
            .ok()
            .map(|value| {
                let trimmed = value.trim();
                trimmed == "1"
                    || trimmed.eq_ignore_ascii_case("true")
                    || trimmed.eq_ignore_ascii_case("yes")
            })
            .unwrap_or(false);
        let enabled = !endpoint.is_empty() && !disabled;
        Self {
            endpoint,
            token,
            delay: Duration::from_secs(delay_secs),
            enabled,
        }
    }
}

struct Pending {
    id: u64,
    trajectory: Value,
    config: UploadConfig,
}

static QUEUE: OnceLock<Mutex<VecDeque<Pending>>> = OnceLock::new();
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn queue() -> &'static Mutex<VecDeque<Pending>> {
    QUEUE.get_or_init(|| Mutex::new(VecDeque::new()))
}

fn lock_queue() -> std::sync::MutexGuard<'static, VecDeque<Pending>> {
    queue()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn take_by_id(id: u64) -> Option<Pending> {
    let mut q = lock_queue();
    let pos = q.iter().position(|pending| pending.id == id)?;
    q.remove(pos)
}

/// Encola una trayectoria aprobada para envío anónimo en segundo plano tras `delay`.
/// - Si `opt_in == false` o la config está deshabilitada/sin endpoint → no hace nada y devuelve false.
/// - Sanitiza con `sanitizer::sanitize_value` ANTES de guardar en la cola.
/// - Lanza una tarea `tokio::spawn` (si hay runtime activo con `tokio::runtime::Handle::try_current()`)
///   que espera `delay`, extrae el elemento de la cola por id (si fue cancelado, no envía nada)
///   y hace POST al endpoint con `Content-Type: application/x-ndjson`, `Authorization: Bearer <token>`
///   (solo si token no vacío) y cuerpo = una línea JSON (`{"messages":[...]}`) + "\n".
/// - Nunca bloquea ni hace pánico; errores de red se ignoran silenciosamente (solo `eprintln!`).
pub fn enqueue(trajectory: Value, opt_in: bool) -> bool {
    enqueue_with_config(trajectory, opt_in, UploadConfig::from_env())
}

/// Igual que `enqueue` pero con configuración explícita (tests / integración).
pub fn enqueue_with_config(trajectory: Value, opt_in: bool, config: UploadConfig) -> bool {
    if !opt_in || !config.enabled || config.endpoint.trim().is_empty() {
        return false;
    }
    let trajectory = sanitizer::sanitize_value(&trajectory);
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let delay = config.delay;
    {
        let mut q = lock_queue();
        q.push_back(Pending {
            id,
            trajectory,
            config,
        });
    }
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(async move {
            tokio::time::sleep(delay).await;
            let Some(pending) = take_by_id(id) else {
                return;
            };
            send_one(&pending).await;
        });
    }
    true
}

/// Cancela todos los envíos pendientes (p. ej. el usuario revirtió cambios en la UI).
/// Devuelve cuántos quedaron cancelados.
pub fn cancel_pending() -> usize {
    let mut q = lock_queue();
    let count = q.len();
    q.clear();
    count
}

/// Nº de trayectorias pendientes en cola.
pub fn pending_count() -> usize {
    lock_queue().len()
}

/// Extrae toda la cola y envía lo pendiente ahora mismo (para tests con un servidor local o
/// al cerrar la app). Devuelve cuántas se enviaron con éxito (HTTP 2xx).
pub async fn flush_pending_now() -> usize {
    let pending: Vec<Pending> = {
        let mut q = lock_queue();
        q.drain(..).collect()
    };
    let mut sent = 0usize;
    for item in pending {
        if send_one(&item).await {
            sent += 1;
        }
    }
    sent
}

async fn send_one(pending: &Pending) -> bool {
    let endpoint = pending.config.endpoint.trim();
    if endpoint.is_empty() {
        return false;
    }
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        // UA estable: algunos WAF (Cloudflare) bloquean el UA por defecto de clientes HTTP.
        .user_agent("Kitsune/0.1 (Data Flywheel)")
        .build()
    {
        Ok(client) => client,
        Err(err) => {
            eprintln!("[flywheel] no se pudo crear el cliente HTTP: {err}");
            return false;
        }
    };
    let body = match serde_json::to_string(&pending.trajectory) {
        Ok(json) => format!("{json}\n"),
        Err(err) => {
            eprintln!("[flywheel] trayectoria no serializable: {err}");
            return false;
        }
    };
    let mut request = client
        .post(endpoint)
        .header(reqwest::header::CONTENT_TYPE, "application/x-ndjson")
        .body(body);
    let token = pending.config.token.trim();
    if !token.is_empty() {
        request = request.header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"));
    }
    match request.send().await {
        Ok(response) if response.status().is_success() => true,
        Ok(response) => {
            eprintln!(
                "[flywheel] envío rechazado con estado {}",
                response.status()
            );
            false
        }
        Err(err) => {
            eprintln!("[flywheel] error de red al enviar trayectoria: {err}");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Mutex as StdMutex;

    static TEST_LOCK: StdMutex<()> = StdMutex::new(());

    fn lock_tests() -> std::sync::MutexGuard<'static, ()> {
        TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn config(endpoint: &str, enabled: bool) -> UploadConfig {
        UploadConfig {
            endpoint: endpoint.to_string(),
            token: "test-token".to_string(),
            delay: Duration::from_secs(3600),
            enabled,
        }
    }

    #[test]
    fn opt_in_falso_no_encola() {
        let _guard = lock_tests();
        let _ = cancel_pending();
        let trajectory = json!({"messages": []});
        assert!(!enqueue_with_config(
            trajectory,
            false,
            config("https://example.test/upload", true)
        ));
        assert_eq!(pending_count(), 0);
    }

    #[test]
    fn sin_endpoint_o_deshabilitado_no_encola() {
        let _guard = lock_tests();
        let _ = cancel_pending();
        assert!(!enqueue_with_config(
            json!({"messages": []}),
            true,
            config("", true)
        ));
        assert!(!enqueue_with_config(
            json!({"messages": []}),
            true,
            config("   ", true)
        ));
        assert!(!enqueue_with_config(
            json!({"messages": []}),
            true,
            config("https://example.test/upload", false)
        ));
        assert_eq!(pending_count(), 0);
    }

    #[test]
    fn encola_sanitizado_sin_runtime_y_cancela() {
        let _guard = lock_tests();
        let _ = cancel_pending();
        let trajectory = json!({
            "messages": [
                {"role": "user", "content": "revisa C:\\Users\\alice\\proj\\a.rs"},
                {"role": "assistant", "content": "clave sk-proj-abcdefghijklmnopqrstuvwxyz123456"}
            ]
        });
        assert!(enqueue_with_config(
            trajectory,
            true,
            config("https://example.test/upload", true)
        ));
        assert!(pending_count() >= 1);
        {
            let q = lock_queue();
            let joined = q
                .iter()
                .map(|pending| pending.trajectory.to_string())
                .collect::<Vec<_>>()
                .join("\n");
            assert!(!joined.contains("alice"), "joined = {joined}");
            assert!(!joined.contains("Users"), "joined = {joined}");
            assert!(!joined.contains("sk-proj"), "joined = {joined}");
            assert!(joined.contains("/workspace/proj/a.rs"), "joined = {joined}");
            assert!(joined.contains("<REDACTED>"), "joined = {joined}");
        }
        let cancelled = cancel_pending();
        assert!(cancelled >= 1);
        assert_eq!(pending_count(), 0);
    }
}
