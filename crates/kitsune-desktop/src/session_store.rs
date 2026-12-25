//! Persistencia de sesiones (v2): guarda el snapshot completo de cada pestaña
//! (mensajes con tool cards, telemetría, desglose de contexto, checkpoints,
//! modelo…) en `<state_dir>/sessions.json`. Compatible con la v1 (título +
//! historial user/assistant): al cargar un v1 `messages` queda vacío y `state`
//! migra `history` a mensajes. Tolerante a archivos corruptos o ausentes (el
//! archivo corrupto se respalda best-effort como `sessions.json.bak`).
//!
//! Privacidad: `sessions.json` NO es un almacén cifrado; persiste mensajes,
//! salidas de herramientas y checkpoints que pueden contener información
//! sensible (código, rutas, secretos pegados por accidente). Al persistir se
//! aplica una redacción best-effort de secretos obvios en textos, historial,
//! salidas de tools y `before` de checkpoints, y se restringen los permisos
//! del archivo (ACL del usuario actual en Windows, modo `0600` en Unix)
//! también de forma best-effort. Aun así, evita imprimir secretos en la
//! conversación o en comandos.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{LazyLock, OnceLock};

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::agent::events::{ContextBreakdown, ContextStep, StopReason, UsageTelemetry};
use crate::state::{CardStatus, Checkpoint, UiMessage};

/// Formato en disco de una pestaña guardada.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PersistedSession {
    #[serde(default)]
    pub title: String,
    /// Pares (usuario, asistente) en orden cronológico (compat v1).
    #[serde(default)]
    pub history: Vec<(String, String)>,
    #[serde(default)]
    pub model_id: String,
    #[serde(default)]
    pub messages: Vec<UiMessage>,
    #[serde(default)]
    pub telemetry: UsageTelemetry,
    #[serde(default)]
    pub context_breakdown: ContextBreakdown,
    #[serde(default)]
    pub context_steps: Vec<ContextStep>,
    #[serde(default)]
    pub turns: u32,
    #[serde(default)]
    pub last_iterations: u32,
    #[serde(default)]
    pub last_stop: Option<StopReason>,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub checkpoints: Vec<Checkpoint>,
    #[serde(default)]
    pub updated_at: u64,
}

impl PersistedSession {
    /// ¿La sesión contiene conversación real? (mensajes User/Assistant o
    /// `history` de la v1).
    pub fn has_conversation(&self) -> bool {
        self.messages.iter().any(UiMessage::is_conversation) || !self.history.is_empty()
    }

    /// Normaliza el snapshot antes de guardarlo o tras cargarlo:
    /// - Redacta best-effort secretos obvios en título, historial, textos,
    ///   razonamiento/error, salidas (y `cmd_preview`) de tools y `before` de
    ///   checkpoints. No toca `diff` ni rutas para no corromper código normal.
    /// - En mensajes Assistant: cierra streaming/razonamiento en vuelo
    ///   (`streaming=false`, `reasoning_active=false`, `think_started=None`).
    /// - Cada tool card con estado `Running` pasa a `Cancelled` (no se reanuda
    ///   al reiniciar), se trunca su `output` a `MAX_PERSISTED_TOOL_OUTPUT_CHARS`
    ///   caracteres y se limpian `live_output`/`live_stderr` (transitorios).
    /// - Checkpoints: conserva los `MAX_PERSISTED_CHECKPOINTS_PER_SESSION` más
    ///   recientes (el final del vector es el más nuevo).
    /// - Si `messages` está vacío pero `history` no, no falla: deja que el
    ///   estado migre la v1.
    pub fn sanitize(&mut self) {
        self.title = redact_secrets(&self.title);
        if let Some(last_error) = &mut self.last_error {
            *last_error = redact_secrets(last_error);
        }
        for (user, assistant) in self.history.iter_mut() {
            *user = redact_secrets(user);
            *assistant = redact_secrets(assistant);
        }
        for msg in self.messages.iter_mut() {
            match msg {
                UiMessage::User { text } => {
                    *text = redact_secrets(text);
                }
                UiMessage::Assistant {
                    reasoning,
                    text,
                    tools,
                    streaming,
                    reasoning_active,
                    think_started,
                    error,
                    ..
                } => {
                    *streaming = false;
                    *reasoning_active = false;
                    *think_started = None;
                    *reasoning = redact_secrets(reasoning);
                    *text = redact_secrets(text);
                    if let Some(error) = error {
                        *error = redact_secrets(error);
                    }
                    for tool in tools.iter_mut() {
                        if tool.status == CardStatus::Running {
                            tool.status = CardStatus::Cancelled;
                        }
                        tool.cmd_preview = redact_secrets(&tool.cmd_preview);
                        tool.output = redact_secrets(&tool.output);
                        // Redactar secretos también en el diff (before/after) de
                        // la tool card. Las regex son conservadoras: no alteran
                        // código, rutas ni URLs normales.
                        if let Some(diff) = &mut tool.diff {
                            diff.before = redact_secrets(&diff.before);
                            diff.after = redact_secrets(&diff.after);
                        }
                        // Atajo por bytes: si en bytes no supera el tope, en chars tampoco.
                        if tool.output.len() > MAX_PERSISTED_TOOL_OUTPUT_CHARS {
                            tool.output = tool
                                .output
                                .chars()
                                .take(MAX_PERSISTED_TOOL_OUTPUT_CHARS)
                                .collect();
                        }
                        tool.live_output.clear();
                        tool.live_stderr.clear();
                    }
                }
                UiMessage::Compaction { summary, .. } => {
                    *summary = redact_secrets(summary);
                }
                UiMessage::Notice { text, .. } => {
                    *text = redact_secrets(text);
                }
            }
        }
        for checkpoint in self.checkpoints.iter_mut() {
            checkpoint.before = redact_secrets(&checkpoint.before);
        }
        if self.checkpoints.len() > MAX_PERSISTED_CHECKPOINTS_PER_SESSION {
            let keep_from = self.checkpoints.len() - MAX_PERSISTED_CHECKPOINTS_PER_SESSION;
            self.checkpoints.drain(0..keep_from);
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct SessionsFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    sessions: Vec<PersistedSession>,
}

const SESSIONS_VERSION: u32 = 2;
/// Máximo de pestañas guardadas (las más recientes).
pub const MAX_PERSISTED_SESSIONS: usize = 20;
/// Tope de caracteres de la salida de una tool card al persistirla.
pub const MAX_PERSISTED_TOOL_OUTPUT_CHARS: usize = 12_000;
/// Máximo de checkpoints guardados por sesión (los más recientes).
pub const MAX_PERSISTED_CHECKPOINTS_PER_SESSION: usize = 8;

const REDACTED: &str = "[REDACTADO]";

/// Tokens con prefijo reconocible (`sk-…`/`sk_…`, `nvapi-…`, `ghp-…`,
/// `xoxb-…`, `hf_…`/ `hf-…`, …). El separador acepta `-` o `_` para cubrir
/// `hf_…` (HuggingFace) sin alterar identificadores de código cortos.
static SECRET_TOKEN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:sk|nvapi|ghp|gho|ghs|github_pat|xox[baprs]|hf)[_-][A-Za-z0-9_\-]{12,}\b")
        .expect("regex estática de tokens")
});
/// Cabeceras `Authorization: Bearer <token>`.
static BEARER_SECRET_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(bearer\s+)[A-Za-z0-9._\-]{16,}").expect("regex estática de bearer")
});
/// Asignaciones `api_key=…`, `token: …`, `secret="…"`, `password=…`.
static KEY_VALUE_SECRET_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)((?:api[_-]?key|token|secret|password)\s*[:=]\s*["']?)[A-Za-z0-9._\-]{16,}"#)
        .expect("regex estática de asignaciones")
});

/// Redacta best-effort secretos obvios antes de persistir: tokens con prefijo
/// conocido, `Bearer …` y asignaciones `api_key`/`token`/`secret`/`password`.
/// Deliberadamente conservador para no alterar código, rutas ni URLs normales.
fn redact_secrets(text: &str) -> String {
    let tokens = SECRET_TOKEN_RE.replace_all(text, REDACTED);
    let bearers = BEARER_SECRET_RE.replace_all(&tokens, "${1}[REDACTADO]");
    KEY_VALUE_SECRET_RE
        .replace_all(&bearers, "${1}[REDACTADO]")
        .into_owned()
}

/// Restringe los permisos del archivo al usuario actual (best-effort, ignorando
/// cualquier fallo). Delega en la caché de ACL de `preferences_store` para no
/// lanzar `icacls` en cada guardado.
fn restrict_file_permissions(path: &Path) {
    crate::preferences_store::restrict_permissions(path);
}

/// Renombra best-effort un `sessions.json` corrupto a `sessions.json.bak` para
/// no sobrescribirlo silenciosamente en el siguiente guardado.
fn backup_corrupt_file(path: &Path) {
    let backup = path.with_extension("json.bak");
    let _ = std::fs::remove_file(&backup);
    if std::fs::rename(path, &backup).is_ok() {
        restrict_file_permissions(&backup);
    }
}

/// Carga las sesiones guardadas (v1 o v2). Si el archivo no existe o no se
/// puede leer devuelve una lista vacía. Si existe pero el JSON es inválido (o
/// no contiene el array `sessions`), lo renombra best-effort a
/// `sessions.json.bak` y devuelve una lista vacía (la app arranca en la
/// bienvenida sin sobrescribir el archivo corrupto). Cada sesión se normaliza
/// con `sanitize`.
pub fn load_sessions(path: &Path) -> Vec<PersistedSession> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    // Se parsea a `Value` y se deserializa cada sesión por separado para que
    // una entrada corrupta no invalide al resto.
    let Ok(root) = serde_json::from_str::<serde_json::Value>(&text) else {
        backup_corrupt_file(path);
        return Vec::new();
    };
    let Some(array) = root.get("sessions").and_then(|value| value.as_array()) else {
        backup_corrupt_file(path);
        return Vec::new();
    };
    // v1 y v2 comparten estructura: en v1 los campos nuevos quedan con sus
    // valores por defecto (`#[serde(default)]`) y `history` trae la conversación.
    let mut sessions: Vec<PersistedSession> = array
        .iter()
        .filter_map(|value| serde_json::from_value::<PersistedSession>(value.clone()).ok())
        .filter(|s| s.has_conversation())
        .map(|mut s| {
            s.sanitize();
            s
        })
        .collect();
    if sessions.len() > MAX_PERSISTED_SESSIONS {
        let keep_from = sessions.len() - MAX_PERSISTED_SESSIONS;
        sessions.drain(0..keep_from);
    }
    sessions
}

/// Guarda las sesiones de forma atómica (tmp + rename con fallback directo),
/// restringiendo los permisos del archivo resultante (best-effort). Filtra
/// sesiones sin conversación, normaliza copias con `sanitize` (incluida la
/// redacción de secretos obvios; el estado en memoria no se muta) y conserva
/// como máximo las `MAX_PERSISTED_SESSIONS` más recientes.
pub fn save_sessions(path: &Path, sessions: &[PersistedSession]) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|e| format!("crear {:?}: {e}", parent))?;
    }
    let filtered: Vec<PersistedSession> = sessions
        .iter()
        .filter(|s| s.has_conversation())
        .map(|s| {
            let mut copy = s.clone();
            copy.sanitize();
            copy
        })
        .collect();
    let start = filtered.len().saturating_sub(MAX_PERSISTED_SESSIONS);
    let trimmed: Vec<PersistedSession> = filtered[start..].to_vec();
    let file = SessionsFile {
        version: SESSIONS_VERSION,
        sessions: trimmed,
    };
    let json = serde_json::to_string_pretty(&file).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, json.as_bytes()).is_ok() && std::fs::rename(&tmp, path).is_ok() {
        restrict_file_permissions(path);
        return Ok(());
    }
    let _ = std::fs::remove_file(&tmp);
    std::fs::write(path, json.as_bytes()).map_err(|e| format!("escribir {:?}: {e}", path))?;
    restrict_file_permissions(path);
    Ok(())
}

/// Trabajo de escritura para el hilo guardián de sesiones.
struct SaveJob {
    path: PathBuf,
    sessions: Vec<PersistedSession>,
    /// Avisos de `save_sessions_blocking`: se notifican solo cuando el snapshot
    /// más reciente del lote coalescido ya está en disco.
    done: Vec<Sender<()>>,
    /// Número de trabajos encolados que representa este lote (para el contador
    /// global de escrituras pendientes).
    queued: usize,
}

/// Escrituras de sesiones encoladas pendientes de volcar a disco. Permite que
/// el cierre de la app espere el flush en segundo plano con timeout sin
/// bloquear el hilo de UI.
static PENDING_SAVES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn register_job() {
    PENDING_SAVES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
}

fn complete_jobs(n: usize) {
    let mut remaining = n;
    while remaining > 0 {
        match PENDING_SAVES.try_update(
            std::sync::atomic::Ordering::SeqCst,
            std::sync::atomic::Ordering::SeqCst,
            |current| Some(current.saturating_sub(1)),
        ) {
            Ok(_) => remaining -= 1,
            Err(_) => break,
        }
    }
}

/// Espera (como máximo `timeout`) a que el hilo escritor vuelque todas las
/// sesiones encoladas. Pensado para llamarse tras cerrar la UI.
pub fn wait_pending_writes(timeout: std::time::Duration) -> bool {
    let start = std::time::Instant::now();
    while PENDING_SAVES.load(std::sync::atomic::Ordering::SeqCst) > 0 {
        if start.elapsed() >= timeout {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    true
}

/// Fusiona un trabajo más nuevo en el actual conservando los avisos de ambos:
/// los `save_sessions_blocking` pendientes deben despertar cuando se escriba el
/// snapshot más reciente, no al reemplazar su trabajo.
fn merge_pending(mut current: SaveJob, incoming: SaveJob) -> SaveJob {
    current.path = incoming.path;
    current.sessions = incoming.sessions;
    current.done.extend(incoming.done);
    current.queued = current.queued.saturating_add(incoming.queued);
    current
}

/// Escribe el trabajo y, solo después, notifica a todos los que esperaban.
fn write_job(job: &SaveJob) {
    if let Err(err) = save_sessions(&job.path, &job.sessions) {
        eprintln!("No se pudieron guardar las sesiones: {err}");
    }
    for done in &job.done {
        let _ = done.send(());
    }
    complete_jobs(job.queued);
}

/// Canal global hacia el hilo escritor; se crea perezosamente una sola vez.
/// Si el hilo no pudo arrancar no se cachea `None` para siempre: las llamadas
/// posteriores reintentan la inicialización.
static SAVE_TX: OnceLock<Option<Sender<SaveJob>>> = OnceLock::new();
/// Protege el arranque del hilo escritor para no duplicarlo si varias llamadas
/// llegan a la vez antes de que se cachee el sender.
static SAVE_INIT: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn save_sender() -> Option<&'static Sender<SaveJob>> {
    // Fast path: ya hay un sender listo.
    if let Some(sender) = SAVE_TX.get().and_then(Option::as_ref) {
        return Some(sender);
    }
    let _guard = SAVE_INIT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // Doble comprobación bajo el candado: otro hilo pudo inicializar mientras
    // esperábamos.
    if let Some(sender) = SAVE_TX.get().and_then(Option::as_ref) {
        return Some(sender);
    }
    let (tx, rx) = mpsc::channel::<SaveJob>();
    let sender = match std::thread::Builder::new()
        .name("kitsune-session-saver".into())
        .spawn(move || session_saver_loop(rx))
    {
        Ok(_handle) => Some(tx),
        Err(_) => None,
    };
    // Solo cachear si arrancó el hilo: si falló, no se guarda `None` para que
    // las llamadas posteriores puedan reintentar.
    if sender.is_some() {
        let _ = SAVE_TX.set(sender);
    }
    SAVE_TX.get().and_then(Option::as_ref)
}

/// Bucle del hilo escritor: coalesce los trabajos pendientes (gana el snapshot
/// más reciente) y serializa + escribe de forma atómica fuera del hilo de UI.
fn session_saver_loop(rx: Receiver<SaveJob>) {
    let mut pending = rx.recv();
    while let Ok(mut job) = pending {
        // Drenar la cola: si llegaron varios guardados mientras el anterior se
        // escribía, solo interesa el último snapshot (el estado más nuevo).
        // Los avisos `done` de todos los trabajos coalescidos se conservan y
        // se notifican tras escribir el snapshot más reciente, para que ningún
        // `save_sessions_blocking` despierte antes de que su estado (o uno más
        // nuevo) esté en disco.
        loop {
            match rx.try_recv() {
                Ok(newer) if newer.path == job.path => {
                    job = merge_pending(job, newer);
                }
                Ok(newer) => {
                    // Destino distinto (p. ej. tests en paralelo): escribe el
                    // trabajo actual antes de ocuparse del nuevo.
                    write_job(&job);
                    job = newer;
                }
                Err(_) => break,
            }
        }
        write_job(&job);
        pending = rx.recv();
    }
}

/// Encola el guardado de sesiones en un hilo escritor dedicado (fuera del hilo
/// de UI y del runtime Tokio). Varios envíos seguidos se coalescen: si el
/// escritor aún no tomó el trabajo anterior, solo se escribe el más reciente.
/// Nunca entra en pánico: si el hilo no está disponible escribe síncronamente.
pub fn save_sessions_background(path: PathBuf, sessions: Vec<PersistedSession>) {
    let Some(tx) = save_sender() else {
        if let Err(err) = save_sessions(&path, &sessions) {
            eprintln!("No se pudieron guardar las sesiones: {err}");
        }
        return;
    };
    register_job();
    if let Err(mpsc::SendError(job)) = tx.send(SaveJob {
        path,
        sessions,
        done: Vec::new(),
        queued: 1,
    }) {
        complete_jobs(1);
        // El canal se cerró (hilo escritor caído): último recurso síncrono.
        if let Err(err) = save_sessions(&job.path, &job.sessions) {
            eprintln!("No se pudieron guardar las sesiones: {err}");
        }
    }
}

/// Variante bloqueante: encola el snapshot y espera a que el hilo escritor lo
/// haya escrito (o haya escrito uno más nuevo que lo coalesció). Se usa en
/// tests; en producción el cierre encola el guardado y `main` espera con
/// [`wait_pending_writes`] para no congelar el hilo de UI.
#[cfg(test)]
pub fn save_sessions_blocking(path: PathBuf, sessions: Vec<PersistedSession>) {
    let Some(tx) = save_sender() else {
        if let Err(err) = save_sessions(&path, &sessions) {
            eprintln!("No se pudieron guardar las sesiones: {err}");
        }
        return;
    };
    let (done_tx, done_rx) = mpsc::channel::<()>();
    register_job();
    if let Err(mpsc::SendError(job)) = tx.send(SaveJob {
        path,
        sessions,
        done: vec![done_tx],
        queued: 1,
    }) {
        complete_jobs(1);
        // El canal se cerró (hilo escritor caído): último recurso síncrono.
        if let Err(err) = save_sessions(&job.path, &job.sessions) {
            eprintln!("No se pudieron guardar las sesiones: {err}");
        }
        return;
    }
    // Si el hilo muere antes de avisar, el remitente se suelta y `recv`
    // despierta con error: nunca se queda colgado.
    let _ = done_rx.recv();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::events::DiffInfo;
    use crate::state::ToolCardView;

    fn temp_path(tag: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "kitsune-session-store-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        (dir.clone(), dir.join("sessions.json"))
    }

    fn sample_tool(status: CardStatus) -> ToolCardView {
        ToolCardView {
            call_id: "c1".into(),
            tool: "edit_file".into(),
            cmd_preview: "src/main.rs".into(),
            status,
            duration_us: 1200,
            raw_bytes: 100,
            compressed_bytes: 40,
            tokens_before: 25,
            tokens_after: 10,
            saved_tokens: 15,
            output: "ok".into(),
            live_output: "en vivo".into(),
            live_stderr: "err en vivo".into(),
            artifact: Some("artifacts/x.txt".into()),
            diff: Some(DiffInfo {
                path: "src/main.rs".into(),
                before: "a\n".into(),
                after: "b\n".into(),
                added: 1,
                removed: 1,
            }),
            file_path: Some("src/main.rs".into()),
            expanded: true,
        }
    }

    fn sample_session() -> PersistedSession {
        PersistedSession {
            title: "Arreglar bug".into(),
            history: vec![("hola".into(), "respuesta".into())],
            model_id: "gpt-4o-mini".into(),
            messages: vec![
                UiMessage::User {
                    text: "hola".into(),
                },
                UiMessage::Assistant {
                    id: 7,
                    turn_id: 1,
                    iteration: 1,
                    reasoning: "pensando".into(),
                    reasoning_open: true,
                    reasoning_active: true,
                    think_secs: 0.5,
                    think_started: None,
                    text: "respuesta".into(),
                    tools: vec![sample_tool(CardStatus::Ok)],
                    streaming: true,
                    verified: Some(true),
                    stop_label: Some("completado".into()),
                    error: None,
                },
            ],
            telemetry: UsageTelemetry {
                ttft_ms: Some(120),
                tps: 42.0,
                prompt_tokens: 100,
                completion_tokens: 20,
                cache_read_tokens: 40,
                cache_write_tokens: 0,
                context_tokens: 120,
                context_window: 128_000,
                turn_cost_usd: 0.01,
                session_cost_usd: 0.02,
                compression_saved_tokens: 5,
                prune_saved_tokens: 3,
            },
            context_breakdown: ContextBreakdown {
                files_tokens: 10,
                messages_tokens: 80,
                system_tokens: 30,
                total_tokens: 120,
                window_tokens: 128_000,
                ..ContextBreakdown::default()
            },
            context_steps: vec![ContextStep {
                context_tokens: 120,
                added_tokens: 120,
                cost_usd: 0.02,
            }],
            turns: 1,
            last_iterations: 1,
            last_stop: Some(StopReason::Completed),
            last_error: None,
            checkpoints: vec![Checkpoint {
                turn_id: 1,
                path: "src/main.rs".into(),
                existed: true,
                before: "a\n".into(),
            }],
            updated_at: 1_700_000_000,
        }
    }

    #[test]
    fn roundtrip_v2_conserva_mensajes_tools_telemetria_y_checkpoints() {
        let (dir, path) = temp_path("v2");
        assert!(load_sessions(&path).is_empty());

        let sessions = vec![sample_session(), PersistedSession::default()];
        save_sessions(&path, &sessions).unwrap();
        let loaded = load_sessions(&path);
        assert_eq!(loaded.len(), 1, "las sesiones vacías se filtran");
        let s = &loaded[0];
        assert_eq!(s.title, "Arreglar bug");
        assert_eq!(s.model_id, "gpt-4o-mini");
        assert_eq!(
            s.history,
            vec![("hola".to_string(), "respuesta".to_string())]
        );
        assert_eq!(s.messages.len(), 2);
        match &s.messages[1] {
            UiMessage::Assistant {
                id,
                text,
                tools,
                streaming,
                reasoning_active,
                verified,
                ..
            } => {
                assert_eq!(*id, 7);
                assert_eq!(text, "respuesta");
                assert!(!*streaming);
                assert!(!*reasoning_active);
                assert_eq!(*verified, Some(true));
                assert_eq!(tools.len(), 1);
                let tool = &tools[0];
                assert_eq!(tool.status, CardStatus::Ok);
                assert_eq!(tool.live_output, "", "salida en vivo no se persiste");
                assert_eq!(tool.live_stderr, "");
                let diff = tool.diff.as_ref().expect("diff");
                assert_eq!(diff.path, "src/main.rs");
                assert_eq!(diff.before, "a\n");
                assert_eq!(diff.after, "b\n");
                assert_eq!(diff.added, 1);
                assert_eq!(diff.removed, 1);
            }
            other => panic!("esperaba Assistant, llegó {other:?}"),
        }
        assert_eq!(s.telemetry.context_tokens, 120);
        assert_eq!(s.telemetry.context_window, 128_000);
        assert_eq!(s.telemetry.session_cost_usd, 0.02);
        assert_eq!(s.telemetry.ttft_ms, Some(120));
        assert_eq!(s.context_breakdown.total_tokens, 120);
        assert_eq!(s.context_breakdown.window_tokens, 128_000);
        assert_eq!(s.context_steps.len(), 1);
        assert_eq!(s.context_steps[0].added_tokens, 120);
        assert_eq!(s.turns, 1);
        assert_eq!(s.last_iterations, 1);
        assert_eq!(s.last_stop, Some(StopReason::Completed));
        assert_eq!(s.checkpoints.len(), 1);
        assert_eq!(s.checkpoints[0].path, "src/main.rs");
        assert_eq!(s.updated_at, 1_700_000_000);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn carga_json_v1_y_tolera_corrupcion() {
        let (dir, path) = temp_path("v1");
        std::fs::create_dir_all(&dir).unwrap();
        let v1 = r#"{
            "version": 1,
            "sessions": [
                { "title": "Vieja", "history": [["hola", "mundo"]] },
                { "title": "Vacía", "history": [] }
            ]
        }"#;
        std::fs::write(&path, v1).unwrap();
        let loaded = load_sessions(&path);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].title, "Vieja");
        assert_eq!(
            loaded[0].history,
            vec![("hola".to_string(), "mundo".to_string())]
        );
        assert!(loaded[0].messages.is_empty());
        assert_eq!(loaded[0].model_id, "");
        assert_eq!(loaded[0].telemetry.context_window, 0);

        std::fs::write(&path, "{ corrupto").unwrap();
        assert!(load_sessions(&path).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn carga_sesiones_validas_y_descarta_corruptas() {
        let (dir, path) = temp_path("mixed");
        std::fs::create_dir_all(&dir).unwrap();
        let raw = r#"{
            "version": 2,
            "sessions": [
                { "title": "Válida", "history": [["hola", "mundo"]] },
                { "title": 123, "messages": "no-es-array" },
                "entrada-que-no-es-objeto",
                { "title": "Válida 2", "messages": [
                    { "kind": "user", "text": "pregunta" },
                    { "kind": "assistant", "text": "respuesta", "tools": [
                        { "output": "ok" }
                    ] }
                ] }
            ]
        }"#;
        std::fs::write(&path, raw).unwrap();
        let loaded = load_sessions(&path);
        assert_eq!(
            loaded.len(),
            2,
            "las corruptas se descartan y las válidas se conservan"
        );
        assert_eq!(loaded[0].title, "Válida");
        assert_eq!(loaded[0].history, vec![("hola".into(), "mundo".into())]);
        assert_eq!(loaded[1].title, "Válida 2");
        let tool = loaded[1]
            .messages
            .iter()
            .find_map(|m| match m {
                UiMessage::Assistant { tools, .. } => tools.first().cloned(),
                _ => None,
            })
            .expect("tool card mínima");
        assert_eq!(tool.call_id, "");
        assert_eq!(tool.tool, "");
        assert_eq!(tool.status, CardStatus::Cancelled);
        assert_eq!(tool.output, "ok");
        // Raíz corrupta o sin array `sessions` → vacío (comportamiento previo).
        std::fs::write(&path, "{ roto").unwrap();
        assert!(load_sessions(&path).is_empty());
        std::fs::write(&path, r#"{"sessions": "no-array"}"#).unwrap();
        assert!(load_sessions(&path).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sanitize_normaliza_streaming_running_y_trunca_salida() {
        let mut session = sample_session();
        let huge = "x".repeat(MAX_PERSISTED_TOOL_OUTPUT_CHARS + 500);
        if let UiMessage::Assistant {
            streaming,
            reasoning_active,
            think_started,
            tools,
            ..
        } = &mut session.messages[1]
        {
            *streaming = true;
            *reasoning_active = true;
            *think_started = Some(std::time::Instant::now());
            tools[0].status = CardStatus::Running;
            tools[0].output = huge;
            tools[0].live_output = "live".into();
            tools[0].live_stderr = "err".into();
            tools[0].expanded = true;
        }
        session.checkpoints = (0..12)
            .map(|i| Checkpoint {
                turn_id: i,
                path: format!("f{i}.txt"),
                existed: true,
                before: format!("v{i}"),
            })
            .collect();
        session.sanitize();
        match &session.messages[1] {
            UiMessage::Assistant {
                streaming,
                reasoning_active,
                think_started,
                tools,
                ..
            } => {
                assert!(!*streaming);
                assert!(!*reasoning_active);
                assert!(think_started.is_none());
                let tool = &tools[0];
                assert_eq!(tool.status, CardStatus::Cancelled);
                assert_eq!(tool.output.chars().count(), MAX_PERSISTED_TOOL_OUTPUT_CHARS);
                assert!(tool.live_output.is_empty());
                assert!(tool.live_stderr.is_empty());
                assert!(tool.expanded, "no toca el resto de campos");
            }
            _ => panic!("esperaba Assistant"),
        }
        assert_eq!(
            session.checkpoints.len(),
            MAX_PERSISTED_CHECKPOINTS_PER_SESSION
        );
        // Conserva los más recientes (turn_id 4..11).
        assert_eq!(session.checkpoints.first().unwrap().turn_id, 4);
        assert_eq!(session.checkpoints.last().unwrap().turn_id, 11);
        // Un snapshot con solo history no falla y sigue siendo válido.
        let mut legacy = PersistedSession {
            title: "Legacy".into(),
            history: vec![("u".into(), "a".into())],
            ..Default::default()
        };
        legacy.sanitize();
        assert!(legacy.has_conversation());
    }

    #[test]
    fn limita_a_las_ultimas_sesiones() {
        let (dir, path) = temp_path("limit");
        let sessions: Vec<PersistedSession> = (0..MAX_PERSISTED_SESSIONS + 5)
            .map(|i| PersistedSession {
                title: format!("S{i}"),
                history: vec![(format!("u{i}"), String::new())],
                ..Default::default()
            })
            .collect();
        save_sessions(&path, &sessions).unwrap();
        let loaded = load_sessions(&path);
        assert_eq!(loaded.len(), MAX_PERSISTED_SESSIONS);
        assert_eq!(loaded.first().unwrap().title, "S5");
        assert_eq!(
            loaded.last().unwrap().title,
            format!("S{}", MAX_PERSISTED_SESSIONS + 4)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn guardado_en_segundo_plano_coalesce_y_escribe_el_ultimo() {
        let (dir, path) = temp_path("bg");
        let first = vec![PersistedSession {
            title: "Primera".into(),
            history: vec![("u1".into(), "a1".into())],
            ..Default::default()
        }];
        let second = vec![PersistedSession {
            title: "Segunda".into(),
            history: vec![("u2".into(), "a2".into())],
            ..Default::default()
        }];
        save_sessions_background(path.clone(), first);
        save_sessions_background(path.clone(), second.clone());
        // La variante bloqueante espera al hilo escritor y garantiza el orden:
        // al volver, el archivo debe contener el último snapshot.
        save_sessions_blocking(
            path.clone(),
            vec![PersistedSession {
                title: "Tercera".into(),
                history: vec![("u3".into(), "a3".into())],
                ..Default::default()
            }],
        );
        let loaded = load_sessions(&path);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].title, "Tercera");
        // `wait_pending_writes` espera el volcado de trabajos en segundo plano.
        save_sessions_background(path.clone(), second);
        assert!(wait_pending_writes(std::time::Duration::from_secs(5)));
        let loaded = load_sessions(&path);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].title, "Segunda");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_sender_cache_exito_y_reutiliza_mismo_sender() {
        let tx1 = save_sender().expect("el hilo escritor debe arrancar");
        let tx2 = save_sender().expect("se reutiliza el sender cacheado");
        assert!(
            std::ptr::eq(tx1, tx2),
            "debe devolver el mismo sender cacheado en llamadas posteriores"
        );
    }

    #[test]
    fn json_corrupto_se_respalda_en_bak() {
        let (dir, path) = temp_path("corrupt-bak");
        std::fs::create_dir_all(&dir).unwrap();
        let corrupt = "{ esto no es json";
        std::fs::write(&path, corrupt).unwrap();
        assert!(load_sessions(&path).is_empty());
        let backup = path.with_extension("json.bak");
        assert!(!path.exists(), "el archivo corrupto se mueve al respaldo");
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), corrupt);

        // Un nuevo archivo corrupto reemplaza al respaldo anterior sin fallar.
        std::fs::write(&path, r#"{"sessions": "no-array"}"#).unwrap();
        assert!(load_sessions(&path).is_empty());
        assert!(!path.exists());
        assert_eq!(
            std::fs::read_to_string(&backup).unwrap(),
            r#"{"sessions": "no-array"}"#
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn redacta_secretos_obvios_sin_tocar_codigo_normal() {
        assert_eq!(redact_secrets("sk-abcdefghijklmnop"), "[REDACTADO]");
        assert_eq!(redact_secrets("nvapi-1234567890abcdef"), "[REDACTADO]");
        assert_eq!(redact_secrets("ghp-abcdefghijkl"), "[REDACTADO]");
        assert_eq!(redact_secrets("xoxb-1234567890-abcdef"), "[REDACTADO]");
        assert_eq!(redact_secrets("hf_abcdefghijklmnop"), "[REDACTADO]");
        assert_eq!(redact_secrets("hf-abcdefghijklmnop"), "[REDACTADO]");
        assert_eq!(
            redact_secrets("Authorization: Bearer abcdefghijklmnop.qrstuvwx-yz_1234"),
            "Authorization: Bearer [REDACTADO]"
        );
        assert_eq!(
            redact_secrets(r#"api_key = "abcdefghijklmnop1234""#),
            r#"api_key = "[REDACTADO]""#
        );
        assert_eq!(
            redact_secrets("token: abcdefghijklmnop1234"),
            "token: [REDACTADO]"
        );
        assert_eq!(
            redact_secrets("password=supersecreto123456"),
            "password=[REDACTADO]"
        );
        // Textos normales (código, rutas, URLs, valores cortos) no se tocan.
        let normal = "fn main() {\n    let path = \"src/main.rs\";\n    let url = \"https://example.com/api/v1?lang=es&limit=20\";\n    let token = next_token();\n    let password = \"demo\";\n}\n";
        assert_eq!(redact_secrets(normal), normal);
    }

    #[test]
    fn sanitize_redacta_secretos_en_diff_before_y_after() {
        let mut session = sample_session();
        if let UiMessage::Assistant { tools, .. } = &mut session.messages[1] {
            tools[0].diff = Some(DiffInfo {
                path: "src/main.rs".into(),
                before: "let key = sk-abcdefghijklmnop;\nlet tok = hf_abcdefghijklmnop;\n".into(),
                after:
                    "let url = \"https://example.com/api\";\nlet pat = github_pat_xyz1234567890;\n"
                        .into(),
                added: 2,
                removed: 2,
            });
        }
        session.sanitize();
        match &session.messages[1] {
            UiMessage::Assistant { tools, .. } => {
                let diff = tools[0].diff.as_ref().expect("diff");
                assert_eq!(
                    diff.before,
                    "let key = [REDACTADO];\nlet tok = [REDACTADO];\n"
                );
                assert_eq!(
                    diff.after,
                    "let url = \"https://example.com/api\";\nlet pat = [REDACTADO];\n"
                );
                // El resto de la tarjeta sigue intacta.
                assert_eq!(diff.path, "src/main.rs");
                assert_eq!(diff.added, 2);
                assert_eq!(diff.removed, 2);
            }
            other => panic!("esperaba Assistant, llegó {other:?}"),
        }
    }

    #[test]
    fn persistencia_redacta_secretos_sin_mutar_el_estado_vivo() {
        let (dir, path) = temp_path("redact");
        let mut session = sample_session();
        session.title = "Usa sk-abcdefghijklmnop".into();
        session.history = vec![(
            "mi token: ghp-abcdefghijkl".into(),
            "Authorization: Bearer abcdefghijklmnop123456".into(),
        )];
        if let UiMessage::User { text } = &mut session.messages[0] {
            *text = r#"api_key = "abcdefghijklmnop1234""#.into();
        }
        if let UiMessage::Assistant { tools, .. } = &mut session.messages[1] {
            tools[0].output = "token=abcdefghijklmnop1234".into();
        }
        session.checkpoints[0].before = "password=supersecreto123456\n".into();

        save_sessions(&path, std::slice::from_ref(&session)).unwrap();
        // El estado vivo en memoria no se muta: solo se redacta la copia persistida.
        if let UiMessage::User { text } = &session.messages[0] {
            assert_eq!(text, r#"api_key = "abcdefghijklmnop1234""#);
        }
        assert_eq!(
            session.checkpoints[0].before,
            "password=supersecreto123456\n"
        );

        let loaded = load_sessions(&path);
        assert_eq!(loaded.len(), 1);
        let s = &loaded[0];
        assert_eq!(s.title, "Usa [REDACTADO]");
        assert_eq!(s.history[0].0, "mi token: [REDACTADO]");
        assert_eq!(s.history[0].1, "Authorization: Bearer [REDACTADO]");
        match &s.messages[0] {
            UiMessage::User { text } => assert_eq!(text, r#"api_key = "[REDACTADO]""#),
            other => panic!("esperaba User, llegó {other:?}"),
        }
        match &s.messages[1] {
            UiMessage::Assistant { tools, .. } => {
                assert_eq!(tools[0].output, "token=[REDACTADO]");
                // Los diffs no se tocan.
                let diff = tools[0].diff.as_ref().expect("diff");
                assert_eq!(diff.before, "a\n");
                assert_eq!(diff.after, "b\n");
            }
            other => panic!("esperaba Assistant, llegó {other:?}"),
        }
        assert_eq!(s.checkpoints[0].before, "password=[REDACTADO]\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_pending_conserva_los_avisos_hasta_escribir_el_ultimo_snapshot() {
        let (dir, path) = temp_path("merge");
        let (tx_a, rx_a) = mpsc::channel();
        let job_a = SaveJob {
            path: path.clone(),
            sessions: vec![PersistedSession {
                title: "A".into(),
                history: vec![("u".into(), "a".into())],
                ..Default::default()
            }],
            done: vec![tx_a],
            queued: 1,
        };
        let (tx_b, rx_b) = mpsc::channel();
        let job_b = SaveJob {
            path: path.clone(),
            sessions: vec![PersistedSession {
                title: "B".into(),
                history: vec![("u".into(), "b".into())],
                ..Default::default()
            }],
            done: vec![tx_b],
            queued: 1,
        };
        let merged = merge_pending(job_a, job_b);
        assert_eq!(merged.sessions[0].title, "B");
        assert_eq!(
            merged.done.len(),
            2,
            "conserva los avisos del trabajo antiguo y del nuevo"
        );
        assert!(rx_a.try_recv().is_err(), "aún no se escribió nada");
        // Mismo orden que el hilo escritor: primero persiste el snapshot más
        // reciente y después despierta a todos los que esperaban.
        write_job(&merged);
        assert!(
            rx_a.try_recv().is_ok(),
            "el aviso antiguo despierta tras escribir B"
        );
        assert!(rx_b.try_recv().is_ok());
        let loaded = load_sessions(&path);
        assert_eq!(loaded[0].title, "B");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
