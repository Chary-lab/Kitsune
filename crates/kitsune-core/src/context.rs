//! Compactación de contexto cache-safe (H3).
//!
//! Mantiene congelado el prefijo de sistema y conserva siempre el sufijo
//! reciente (incluida la cadena actual de tool-calls), sustituyendo los
//! mensajes antiguos por un resumen determinista. No llama al LLM.

use serde_json::{json, Value};

pub const SUMMARY_PREFIX: &str = "[Resumen de contexto compactado]";
/// Ventana de contexto por defecto si el modelo no publica una reconocible.
pub const DEFAULT_CONTEXT_WINDOW_TOKENS: usize = 128_000;
/// Presupuesto mínimo aceptado al detectar una ventana muy pequeña.
pub const MIN_CONTEXT_BUDGET_TOKENS: usize = 4_000;

/// Porcentaje del presupuesto a partir del cual se poda (micro-compactación).
pub const PRUNE_TRIGGER_PERCENT: usize = 50;
/// Porcentaje de la ventana del modelo que dispara la autocompactación (deja
/// margen para la respuesta sin esperar a llenar la ventana).
pub const DEFAULT_AUTOCOMPACT_PERCENT: usize = 80;
/// Porcentaje de la ventana al que se reduce el historial tras compactar.
pub const DEFAULT_AUTOCOMPACT_TARGET_PERCENT: usize = 60;

fn env_percent(key: &str, default: usize, min: usize, max: usize) -> usize {
    std::env::var(key)
        .ok()
        .and_then(|raw| raw.trim().parse::<usize>().ok())
        .map(|value| value.clamp(min, max))
        .unwrap_or(default)
}

/// `KITSUNE_AUTOCOMPACT=0/false/off/no` desactiva la autocompactación (la poda
/// sigue activa). Activada por defecto.
pub fn autocompact_enabled_from_env() -> bool {
    !std::env::var("KITSUNE_AUTOCOMPACT")
        .map(|raw| {
            matches!(
                raw.trim().to_ascii_lowercase().as_str(),
                "0" | "false" | "no" | "off"
            )
        })
        .unwrap_or(false)
}

/// `KITSUNE_AUTOCOMPACT_PERCENT` (50..=99, por defecto 90).
pub fn autocompact_percent_from_env() -> usize {
    env_percent(
        "KITSUNE_AUTOCOMPACT_PERCENT",
        DEFAULT_AUTOCOMPACT_PERCENT,
        50,
        99,
    )
}

/// `KITSUNE_AUTOCOMPACT_TARGET_PERCENT` (20..=90, por defecto 70), siempre por
/// debajo del umbral de disparo.
pub fn autocompact_target_percent_from_env() -> usize {
    let threshold = autocompact_percent_from_env();
    env_percent(
        "KITSUNE_AUTOCOMPACT_TARGET_PERCENT",
        DEFAULT_AUTOCOMPACT_TARGET_PERCENT,
        20,
        90,
    )
    .min(threshold.saturating_sub(5).max(10))
}

/// Estimación rápida de tokens (~4 caracteres por token) con margen por mensaje.
pub fn estimate_tokens(text: &str) -> usize {
    (text.chars().count()).div_ceil(4)
}

/// Tokens estimados de un mensaje (contenido, nombre y tool-calls).
pub fn message_tokens(message: &Value) -> usize {
    let mut total = 4;
    for key in ["content", "name"] {
        match message.get(key) {
            Some(Value::String(text)) => total += estimate_tokens(text),
            Some(Value::Array(parts)) => {
                for part in parts {
                    match part.get("type").and_then(|value| value.as_str()) {
                        Some("image_url") | Some("image") => total += 765,
                        Some("text") | None => {
                            if let Some(text) = part.get("text").and_then(|value| value.as_str()) {
                                total += estimate_tokens(text);
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    if let Some(calls) = message.get("tool_calls").and_then(|value| value.as_array()) {
        for call in calls {
            total += 4;
            total += estimate_tokens(
                call.pointer("/function/name")
                    .and_then(|value| value.as_str())
                    .unwrap_or(""),
            );
            total += estimate_tokens(
                call.pointer("/function/arguments")
                    .and_then(|value| value.as_str())
                    .unwrap_or(""),
            );
        }
    }
    total
}

/// Tokens estimados del historial completo.
pub fn history_tokens(history: &[Value]) -> usize {
    history.iter().map(message_tokens).sum()
}

/// Desglose del contexto por tipo de mensaje (para el panel Inspector).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ContextBreakdown {
    pub system: usize,
    pub user: usize,
    pub assistant: usize,
    pub tool: usize,
    pub summary: usize,
    pub total: usize,
    pub budget: usize,
}

/// Calcula qué ocupa la ventana de contexto actual.
pub fn context_breakdown(history: &[Value], budget: usize) -> ContextBreakdown {
    let mut out = ContextBreakdown {
        budget,
        ..ContextBreakdown::default()
    };
    for message in history {
        let tokens = message_tokens(message);
        out.total += tokens;
        if is_summary(message) {
            out.summary += tokens;
            continue;
        }
        match role_of(message) {
            "system" => out.system += tokens,
            "user" => out.user += tokens,
            "assistant" => out.assistant += tokens,
            "tool" => out.tool += tokens,
            _ => {}
        }
    }
    out
}

/// Override explícito por entorno (`KITSUNE_CONTEXT_TOKENS`, mínimo 1000).
/// Si está presente, manda sobre la ventana detectada del modelo.
pub fn context_budget_override_from_env() -> Option<usize> {
    std::env::var("KITSUNE_CONTEXT_TOKENS")
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|value| *value >= 1000)
}

/// Resuelve el presupuesto efectivo con prioridades: override explícito →
/// ventana publicada por el proveedor/models.dev → heurística por modelo →
/// ventana por defecto. Aplica el mínimo de seguridad.
pub fn effective_context_budget(
    explicit: Option<usize>,
    published: Option<usize>,
    guessed: Option<usize>,
) -> usize {
    explicit
        .or(published)
        .or(guessed)
        .unwrap_or(DEFAULT_CONTEXT_WINDOW_TOKENS)
        .max(MIN_CONTEXT_BUDGET_TOKENS)
}

/// Resuelve la ventana publicada o estimada para el modelo sin leer entorno:
/// metadatos del proveedor/models.dev → heurística → ventana por defecto.
pub fn resolve_context_window(
    cache: Option<&crate::models_cache::ModelsCache>,
    provider: &str,
    model: &str,
) -> (usize, &'static str) {
    let published = cache
        .and_then(|cache| cache.context_window(provider, model))
        .map(|v| v as usize);
    if let Some(tokens) = published {
        return (
            tokens.max(MIN_CONTEXT_BUDGET_TOKENS),
            "catálogo del proveedor",
        );
    }
    let guessed = crate::models_cache::guess_context_window(model).map(|v| v as usize);
    if let Some(tokens) = guessed {
        return (tokens.max(MIN_CONTEXT_BUDGET_TOKENS), "estimada por modelo");
    }
    (DEFAULT_CONTEXT_WINDOW_TOKENS, "por defecto")
}

/// Ventana de contexto efectiva con una caché de modelos ya cargada y su
/// origen legible (`KITSUNE_CONTEXT_TOKENS`, `catálogo del proveedor`,
/// `estimada por modelo` o `por defecto`).
pub fn context_window_source_with(
    cache: Option<&crate::models_cache::ModelsCache>,
    provider: &str,
    model: &str,
) -> (usize, &'static str) {
    if let Some(explicit) = context_budget_override_from_env() {
        return (
            explicit.max(MIN_CONTEXT_BUDGET_TOKENS),
            "KITSUNE_CONTEXT_TOKENS",
        );
    }
    resolve_context_window(cache, provider, model)
}

/// Ventana de contexto efectiva para un proveedor/modelo y su origen. La caché
/// de modelos (`models_cache.json`) se lee una vez por proceso.
pub fn context_window_source(provider: &str, model: &str) -> (usize, &'static str) {
    static CACHE: std::sync::OnceLock<Option<crate::models_cache::ModelsCache>> =
        std::sync::OnceLock::new();
    if let Some(explicit) = context_budget_override_from_env() {
        return (
            explicit.max(MIN_CONTEXT_BUDGET_TOKENS),
            "KITSUNE_CONTEXT_TOKENS",
        );
    }
    let cache = CACHE.get_or_init(|| {
        let paths = crate::Paths::from_env();
        if paths.models_cache_path().is_file() {
            Some(crate::models_cache::ModelsCache::load(&paths))
        } else {
            None
        }
    });
    context_window_source_with(cache.as_ref(), provider, model)
}

/// Presupuesto de contexto automático para el proveedor/modelo activo.
pub fn context_budget_for_model(provider: &str, model: &str) -> usize {
    context_window_source(provider, model).0
}

/// Compatibilidad: override de entorno o ventana por defecto (128 000).
pub fn context_budget_from_env() -> usize {
    context_budget_override_from_env().unwrap_or(DEFAULT_CONTEXT_WINDOW_TOKENS)
}

/// Resultado de intentar compactar el historial.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CompactionReport {
    pub compacted: bool,
    pub removed_messages: usize,
    pub removed_tool_calls: usize,
    pub tokens_before: usize,
    pub tokens_after: usize,
}

fn is_summary(message: &Value) -> bool {
    message.get("role").and_then(|value| value.as_str()) == Some("user")
        && message
            .get("content")
            .and_then(|value| value.as_str())
            .map(|content| content.starts_with(SUMMARY_PREFIX))
            .unwrap_or(false)
}

fn role_of(message: &Value) -> &str {
    message
        .get("role")
        .and_then(|value| value.as_str())
        .unwrap_or("")
}

fn count_tool_calls(messages: &[Value]) -> usize {
    messages
        .iter()
        .map(|message| {
            message
                .get("tool_calls")
                .and_then(|value| value.as_array())
                .map(|calls| calls.len())
                .unwrap_or(0)
        })
        .sum()
}

/// Resultado de podar salidas antiguas de herramientas (micro-compactación).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PruneReport {
    pub pruned_messages: usize,
    /// Llamadas a herramientas antiguas cuyos argumentos voluminosos (p. ej.
    /// `write`/`edit` con archivos completos) se sustituyeron por un marcador.
    pub pruned_tool_calls: usize,
    pub tokens_before: usize,
    pub tokens_after: usize,
}

pub const PRUNED_TOOL_PLACEHOLDER: &str =
    "[Salida antigua podada por Kitsune · vuelve a ejecutar la herramienta si la necesitas]";

pub const PRUNED_CALL_ARGUMENTS: &str = "{\"_podado\":\"argumentos antiguos podados por Kitsune\"}";

/// Micro-compactación frugal en dos pasadas:
/// 1. Sustituye el contenido de salidas de herramientas antiguas y grandes por
///    un marcador breve, conservando el prefijo `system`, el último mensaje de
///    usuario y las `keep_recent` salidas más recientes.
/// 2. Compacta los argumentos voluminosos de `tool_calls` de mensajes
///    `assistant` anteriores al último mensaje de usuario (por ejemplo, el
///    contenido completo de un `write` o `edit`), preservando `id`, tipo y
///    nombre para que la secuencia `assistant(tool_calls) → tool` siga siendo
///    válida para el proveedor.
pub fn prune_stale_tool_outputs(
    history: &mut [Value],
    keep_recent: usize,
    min_chars: usize,
) -> PruneReport {
    let tokens_before = history_tokens(history);
    prune_stale_tool_outputs_with_tokens(history, keep_recent, min_chars, tokens_before)
}

/// Variante interna que reutiliza la estimación de tokens ya calculada por el
/// bucle del agente (evita recorrer el historial otra vez solo para el informe).
pub(crate) fn prune_stale_tool_outputs_with_tokens(
    history: &mut [Value],
    keep_recent: usize,
    min_chars: usize,
    tokens_before: usize,
) -> PruneReport {
    let mut report = PruneReport {
        tokens_before,
        tokens_after: tokens_before,
        ..PruneReport::default()
    };
    let min_chars = min_chars.max(80);
    let last_user = history
        .iter()
        .rposition(|message| role_of(message) == "user");

    // Pasada 1: salidas de herramientas antiguas.
    let tool_indices: Vec<usize> = history
        .iter()
        .enumerate()
        .filter(|(_, message)| role_of(message) == "tool")
        .map(|(index, _)| index)
        .collect();
    if tool_indices.len() > keep_recent {
        let cutoff = tool_indices.len() - keep_recent;
        for &index in &tool_indices[..cutoff] {
            if last_user.is_some_and(|user| index > user) {
                continue;
            }
            let Some(content) = history[index]
                .get("content")
                .and_then(|value| value.as_str())
            else {
                continue;
            };
            if content.chars().count() <= min_chars || content.starts_with(PRUNED_TOOL_PLACEHOLDER)
            {
                continue;
            }
            let chars = content.chars().count();
            history[index]["content"] =
                Value::String(format!("{PRUNED_TOOL_PLACEHOLDER} ({chars} caracteres)"));
            report.pruned_messages += 1;
        }
    }

    // Pasada 2: argumentos voluminosos de tool_calls:
    // - anteriores al último mensaje de usuario (turnos previos), y
    // - dentro del turno actual, los anteriores a las `keep_recent` salidas
    //   más recientes (p. ej. `write`/`edit` con archivos completos ya
    //   aplicados), conservando siempre los ids, nombres y los últimos calls.
    let current_turn_cutoff = if keep_recent > 0 && tool_indices.len() > keep_recent {
        let first_kept_tool = tool_indices[tool_indices.len() - keep_recent];
        history[..first_kept_tool]
            .iter()
            .rposition(|message| role_of(message) == "assistant")
            .filter(|index| last_user.is_none_or(|user| *index > user))
    } else {
        None
    };
    if last_user.is_some() || current_turn_cutoff.is_some() {
        let min_args_chars = 120usize;
        for (index, message) in history.iter_mut().enumerate() {
            let eligible = last_user.is_some_and(|user| index < user)
                || current_turn_cutoff.is_some_and(|cutoff| index < cutoff);
            if !eligible || role_of(message) != "assistant" {
                continue;
            }
            let Some(calls) = message
                .get_mut("tool_calls")
                .and_then(|value| value.as_array_mut())
            else {
                continue;
            };
            for call in calls {
                let Some(arguments) = call
                    .pointer_mut("/function/arguments")
                    .and_then(|value| value.as_str())
                    .map(str::to_string)
                else {
                    continue;
                };
                if arguments.chars().count() <= min_args_chars || arguments == PRUNED_CALL_ARGUMENTS
                {
                    continue;
                }
                if let Some(slot) = call.pointer_mut("/function/arguments") {
                    *slot = Value::String(PRUNED_CALL_ARGUMENTS.to_string());
                    report.pruned_tool_calls += 1;
                }
            }
        }
    }

    report.tokens_after = history_tokens(history);
    report
}

fn summary_excerpt(text: &str, max_chars: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max_chars {
        flat
    } else {
        let mut short: String = flat.chars().take(max_chars).collect();
        short.push('…');
        short
    }
}

/// Resumen determinista (sin LLM) del prefijo eliminado al compactar: conserva
/// las últimas indicaciones del usuario, archivos mencionados por las
/// herramientas, herramientas usadas y el último estado del asistente. Acotado
/// a ~1400 caracteres para no inflar el contexto.
pub fn compaction_summary(removed: &[Value]) -> String {
    let removed_messages = removed.len();
    let removed_tool_calls = count_tool_calls(removed);
    let mut prompts: Vec<String> = Vec::new();
    let mut files: Vec<String> = Vec::new();
    let mut tools: Vec<String> = Vec::new();
    let mut last_assistant = String::new();
    let mut todo_state = String::new();
    for message in removed {
        match role_of(message) {
            "user" => {
                if let Some(text) = message.get("content").and_then(|value| value.as_str()) {
                    if !text.starts_with(SUMMARY_PREFIX) {
                        let excerpt = summary_excerpt(text, 140);
                        if !excerpt.is_empty() {
                            prompts.push(excerpt);
                        }
                    }
                }
            }
            "assistant" => {
                if let Some(text) = message.get("content").and_then(|value| value.as_str()) {
                    let excerpt = summary_excerpt(text, 160);
                    if !excerpt.is_empty() {
                        last_assistant = excerpt;
                    }
                }
                if let Some(calls) = message.get("tool_calls").and_then(|value| value.as_array()) {
                    for call in calls {
                        if let Some(name) = call
                            .pointer("/function/name")
                            .and_then(|value| value.as_str())
                        {
                            if !name.is_empty() && !tools.iter().any(|tool| tool == name) {
                                tools.push(name.to_string());
                            }
                        }
                        if let Some(arguments) = call
                            .pointer("/function/arguments")
                            .and_then(|value| value.as_str())
                        {
                            if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(arguments)
                            {
                                for key in ["path", "file", "old_path", "new_path"] {
                                    if let Some(path) =
                                        map.get(key).and_then(|value| value.as_str())
                                    {
                                        if !path.is_empty()
                                            && !files.iter().any(|item| item == path)
                                        {
                                            files.push(path.to_string());
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            "tool" => {
                // Último estado del plan `todo` visible en el prefijo eliminado.
                if let Some(text) = message.get("content").and_then(|value| value.as_str()) {
                    if text.starts_with("Plan actualizado:") {
                        let excerpt = summary_excerpt(text, 200);
                        if !excerpt.is_empty() {
                            todo_state = excerpt;
                        }
                    }
                }
            }
            _ => {}
        }
    }
    let mut out = format!(
        "{SUMMARY_PREFIX} Se omitieron {removed_messages} mensajes anteriores ({removed_tool_calls} llamadas a herramientas) para respetar el presupuesto de contexto. Continúa con la conversación reciente."
    );
    if !prompts.is_empty() {
        let tail: Vec<String> = prompts
            .iter()
            .rev()
            .take(3)
            .rev()
            .cloned()
            .collect::<Vec<_>>();
        out.push_str("\nIndicaciones previas del usuario: ");
        out.push_str(&tail.join(" | "));
    }
    if !files.is_empty() {
        // Los archivos más recientes son los más probables de seguir en uso.
        let recent: Vec<String> = files
            .iter()
            .rev()
            .take(8)
            .rev()
            .cloned()
            .collect::<Vec<_>>();
        out.push_str("\nArchivos mencionados en herramientas: ");
        out.push_str(&recent.join(", "));
    }
    if !tools.is_empty() {
        out.push_str("\nHerramientas usadas: ");
        out.push_str(&tools.join(", "));
    }
    if !todo_state.is_empty() {
        out.push_str("\nPlan de tareas: ");
        out.push_str(&todo_state);
    }
    if !last_assistant.is_empty() {
        out.push_str("\nÚltimo estado del asistente: ");
        out.push_str(&last_assistant);
    }
    out.chars().take(1400).collect()
}

/// Compacta el historial si supera `budget_tokens`.
///
/// - El prefijo `system` no se toca (cache-safe).
/// - Los resúmenes anteriores se regeneran (nunca se duplican).
/// - El sufijo conservado empieza en un mensaje de usuario o en un
///   `assistant` con `tool_calls`; nunca deja mensajes `tool` huérfanos.
/// - Siempre se conserva el último mensaje de usuario y todo lo posterior.
pub fn compact_history(history: &mut Vec<Value>, budget_tokens: usize) -> CompactionReport {
    let tokens_before = history_tokens(history);
    compact_history_with_tokens(history, budget_tokens, tokens_before)
}

/// Variante interna que reutiliza la estimación de tokens ya calculada por el
/// bucle del agente antes de decidir si compacta.
pub(crate) fn compact_history_with_tokens(
    history: &mut Vec<Value>,
    budget_tokens: usize,
    tokens_before: usize,
) -> CompactionReport {
    let budget = budget_tokens.max(512);
    let mut report = CompactionReport {
        tokens_before,
        tokens_after: tokens_before,
        ..CompactionReport::default()
    };
    if tokens_before <= budget || history.len() <= 3 {
        return report;
    }
    let Some(first_body) = history
        .iter()
        .position(|message| role_of(message) != "system")
    else {
        return report;
    };
    if first_body == 0 {
        return report;
    }
    let system_prefix: Vec<Value> = history[..first_body].to_vec();
    let body: Vec<Value> = history[first_body..]
        .iter()
        .filter(|message| !is_summary(message))
        .cloned()
        .collect();
    if body.is_empty() {
        return report;
    }
    let system_tokens = history_tokens(&system_prefix);
    let body_budget = budget.saturating_sub(system_tokens + 96);

    // Elegir el sufijo más largo posible desde el final (al menos el último mensaje).
    let mut start = body.len();
    let mut kept_tokens = 0usize;
    while start > 0 {
        let candidate = message_tokens(&body[start - 1]);
        if start < body.len() && kept_tokens + candidate > body_budget {
            break;
        }
        start -= 1;
        kept_tokens += candidate;
        // No dejar mensajes `tool` sin el `assistant` que los originó.
        while start > 0 && role_of(&body[start]) == "tool" && role_of(&body[start - 1]) != "user" {
            start -= 1;
            kept_tokens += message_tokens(&body[start]);
        }
    }

    // Conservar siempre el último mensaje de usuario y lo que va después.
    if let Some(last_user) = body.iter().rposition(|message| role_of(message) == "user") {
        if last_user < start {
            start = last_user;
            kept_tokens = history_tokens(&body[start..]);
        }
    }
    let _ = kept_tokens;

    // Ajuste final: si el sufijo empieza en un mensaje `tool`, retroceder hasta
    // incluir el `assistant` con tool_calls correspondiente.
    while start > 0 && role_of(&body[start]) == "tool" {
        start -= 1;
    }
    if start == 0 {
        return report;
    }

    let removed = &body[..start];
    let removed_messages = removed.len();
    let removed_tool_calls = count_tool_calls(removed);
    let summary = json!({
        "role": "user",
        "content": compaction_summary(removed)
    });
    let mut new_history = system_prefix;
    new_history.push(summary);
    new_history.extend_from_slice(&body[start..]);

    report.compacted = true;
    report.removed_messages = removed_messages;
    report.removed_tool_calls = removed_tool_calls;
    report.tokens_after = history_tokens(&new_history);
    *history = new_history;
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(role: &str, content: &str) -> Value {
        json!({"role": role, "content": content})
    }

    fn big_history(pairs: usize) -> Vec<Value> {
        let mut history = vec![json!({"role": "system", "content": "Eres Kitsune."})];
        for index in 0..pairs {
            history.push(msg(
                "user",
                &format!("pregunta antigua {index} {}", "x".repeat(120)),
            ));
            history.push(msg(
                "assistant",
                &format!("respuesta antigua {index} {}", "y".repeat(120)),
            ));
        }
        history
    }

    #[test]
    fn historial_corto_no_se_toca() {
        let mut history = big_history(2);
        let before = history.clone();
        let report = compact_history(&mut history, 100_000);
        assert!(!report.compacted);
        assert_eq!(history, before);
        let mut tiny = vec![
            json!({"role": "system", "content": "s"}),
            msg("user", "hola"),
        ];
        assert!(!compact_history(&mut tiny, 10).compacted);
    }

    #[test]
    fn conserva_sistema_sufijo_y_crea_resumen() {
        let mut history = big_history(20);
        history.push(msg("user", "pregunta actual"));
        history.push(json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "read", "arguments": "{\"path\":\"a.txt\"}"}}]
        }));
        history.push(json!({"role": "tool", "tool_call_id": "c1", "content": "contenido leído"}));
        let before = history_tokens(&history);
        let report = compact_history(&mut history, 900);
        assert!(report.compacted, "debería compactar: {report:?}");
        assert_eq!(report.tokens_before, before);
        assert!(report.tokens_after < report.tokens_before);
        assert_eq!(
            history[0],
            json!({"role": "system", "content": "Eres Kitsune."})
        );
        let summaries = history.iter().filter(|m| is_summary(m)).count();
        assert_eq!(summaries, 1);
        assert!(is_summary(&history[1]));
        assert!(history.last().unwrap()["content"] == "contenido leído");
        // La cadena actual de herramientas queda íntegra.
        let user_pos = history
            .iter()
            .position(|m| m["content"] == "pregunta actual")
            .unwrap();
        assert_eq!(history[user_pos + 1]["role"], "assistant");
        assert_eq!(history[user_pos + 2]["role"], "tool");
        for (index, message) in history.iter().enumerate() {
            if role_of(message) == "tool" {
                assert!(index > 0);
                assert_eq!(
                    role_of(&history[index - 1]),
                    "assistant",
                    "tool huérfano en {index}"
                );
            }
        }
    }

    #[test]
    fn no_duplica_resumen_y_conserva_ultimo_usuario() {
        let mut history = big_history(15);
        history.push(msg("user", "último usuario"));
        let _ = compact_history(&mut history, 600);
        let first = history.clone();
        let _ = compact_history(&mut history, 600);
        assert_eq!(history.iter().filter(|m| is_summary(m)).count(), 1);
        assert!(history.iter().any(|m| m["content"] == "último usuario"));
        assert_eq!(history[0]["role"], "system");
        assert!(history.len() <= first.len());
        let _ = compact_history(&mut history, 100_000);
        assert_eq!(history.iter().filter(|m| is_summary(m)).count(), 1);
    }

    #[test]
    fn presupuesto_minimo_conserva_ultimo_turno_y_corta_limpio() {
        let mut history = vec![json!({"role": "system", "content": "s"})];
        for index in 0..6 {
            history.push(msg("user", &format!("u{index} {}", "a".repeat(300))));
            history.push(json!({
                "role": "assistant",
                "content": "",
                "tool_calls": [
                    {"id": format!("c{index}a"), "type": "function", "function": {"name": "grep", "arguments": "{}"}},
                    {"id": format!("c{index}b"), "type": "function", "function": {"name": "read", "arguments": "{}"}}
                ]
            }));
            history.push(json!({"role": "tool", "tool_call_id": format!("c{index}a"), "content": "r".repeat(200)}));
            history.push(json!({"role": "tool", "tool_call_id": format!("c{index}b"), "content": "r".repeat(200)}));
        }
        let report = compact_history(&mut history, 10);
        assert!(report.compacted);
        assert!(report.removed_tool_calls >= 2);
        for (index, message) in history.iter().enumerate() {
            if role_of(message) == "tool" {
                assert!(index > 0 && role_of(&history[index - 1]) != "user");
            }
        }
        // El primer mensaje tras el system/resumen nunca es un `tool`.
        if history.len() > 2 {
            assert_ne!(history[2]["role"], "tool");
        }
    }

    #[test]
    fn desglose_de_contexto_por_rol() {
        let history = vec![
            json!({"role": "system", "content": "sistema largo"}),
            msg("user", "pregunta"),
            msg("assistant", "respuesta"),
            json!({"role": "tool", "tool_call_id": "c1", "content": "salida"}),
            json!({"role": "user", "content": format!("{SUMMARY_PREFIX} resumen")}),
        ];
        let breakdown = context_breakdown(&history, 1000);
        assert_eq!(breakdown.total, history_tokens(&history));
        assert!(breakdown.system > 0);
        assert!(breakdown.user > 0);
        assert!(breakdown.assistant > 0);
        assert!(breakdown.tool > 0);
        assert!(breakdown.summary > 0);
        assert_eq!(
            breakdown.system
                + breakdown.user
                + breakdown.assistant
                + breakdown.tool
                + breakdown.summary,
            breakdown.total
        );
        assert_eq!(breakdown.budget, 1000);
    }

    #[test]
    fn estimacion_de_tokens() {
        assert_eq!(estimate_tokens(""), 0);
        assert_eq!(estimate_tokens("abcd"), 1);
        assert_eq!(estimate_tokens("abcde"), 2);
        assert!(message_tokens(&msg("user", "hola mundo")) > 4);
    }

    #[test]
    fn poda_salidas_antiguas_sin_tocar_recientes_ni_sistema() {
        let mut history = vec![json!({"role": "system", "content": "sistema"})];
        for index in 0..5 {
            history.push(msg("user", &format!("turno {index}")));
            history.push(json!({
                "role": "assistant",
                "content": "",
                "tool_calls": [{"id": format!("c{index}"), "type": "function", "function": {"name": "read", "arguments": "{}"}}]
            }));
            history.push(json!({
                "role": "tool",
                "tool_call_id": format!("c{index}"),
                "content": "x".repeat(1000)
            }));
        }
        let before = history_tokens(&history);
        let report = prune_stale_tool_outputs(&mut history, 2, 500);
        assert_eq!(report.pruned_messages, 3);
        assert_eq!(report.tokens_before, before);
        assert!(report.tokens_after < before);
        assert_eq!(history[0]["content"], "sistema");
        let tool_contents: Vec<&str> = history
            .iter()
            .filter(|message| role_of(message) == "tool")
            .filter_map(|message| message["content"].as_str())
            .collect();
        assert!(tool_contents[0].starts_with(PRUNED_TOOL_PLACEHOLDER));
        assert!(tool_contents[2].starts_with(PRUNED_TOOL_PLACEHOLDER));
        assert_eq!(tool_contents[3], "x".repeat(1000));
        assert_eq!(tool_contents[4], "x".repeat(1000));
        // Idempotente: una segunda pasada no vuelve a podar lo ya podado.
        let again = prune_stale_tool_outputs(&mut history, 2, 500);
        assert_eq!(again.pruned_messages, 0);
    }

    #[test]
    fn poda_no_toca_la_cadena_actual_tras_el_ultimo_usuario() {
        let mut history = vec![json!({"role": "system", "content": "s"})];
        for index in 0..4 {
            history.push(json!({
                "role": "assistant",
                "content": "",
                "tool_calls": [{"id": format!("old{index}"), "type": "function", "function": {"name": "read", "arguments": "{}"}}]
            }));
            history.push(json!({"role": "tool", "tool_call_id": format!("old{index}"), "content": "x".repeat(300)}));
        }
        history.push(msg("user", "tarea actual"));
        for index in 0..3 {
            history.push(json!({
                "role": "assistant",
                "content": "",
                "tool_calls": [{"id": format!("cur{index}"), "type": "function", "function": {"name": "read", "arguments": "{}"}}]
            }));
            history.push(json!({"role": "tool", "tool_call_id": format!("cur{index}"), "content": "y".repeat(300)}));
        }
        let report = prune_stale_tool_outputs(&mut history, 1, 100);
        assert_eq!(report.pruned_messages, 4);
        let after_user: Vec<&str> = history
            .iter()
            .skip_while(|m| m["content"] != "tarea actual")
            .filter(|m| role_of(m) == "tool")
            .filter_map(|m| m["content"].as_str())
            .collect();
        assert!(after_user.iter().all(|content| content.starts_with('y')));
    }

    #[test]
    fn presupuesto_automatico_prioriza_override_ventana_publicada_y_heuristica() {
        assert_eq!(
            effective_context_budget(Some(50_000), Some(1_048_576), Some(128_000)),
            50_000
        );
        assert_eq!(
            effective_context_budget(None, Some(1_048_576), Some(128_000)),
            1_048_576
        );
        assert_eq!(effective_context_budget(None, None, Some(200_000)), 200_000);
        assert_eq!(
            effective_context_budget(None, None, None),
            DEFAULT_CONTEXT_WINDOW_TOKENS
        );
        // Ventanas absurdamente pequeñas se elevan al mínimo de seguridad.
        assert_eq!(
            effective_context_budget(None, Some(100), None),
            MIN_CONTEXT_BUDGET_TOKENS
        );
        // Sin metadatos publicados, la heurística da ventanas realistas.
        assert_eq!(
            resolve_context_window(None, "anthropic", "claude-sonnet-4"),
            (200_000, "estimada por modelo")
        );
        assert_eq!(
            resolve_context_window(None, "nvidia", "nvidia/nemotron-3.5-super-vl-120b-a12b").0,
            1_000_000
        );
        assert_eq!(
            resolve_context_window(None, "openai", "gpt-4o-mini").0,
            128_000
        );
        assert_eq!(
            resolve_context_window(None, "custom", "modelo-raro"),
            (DEFAULT_CONTEXT_WINDOW_TOKENS, "por defecto")
        );
    }

    #[test]
    fn poda_argumentos_grandes_en_turno_actual_conservando_llamadas_recientes() {
        let mut history = vec![
            json!({"role": "system", "content": "s"}),
            msg("user", "edita archivos"),
        ];
        for index in 0..4 {
            history.push(json!({
                "role": "assistant",
                "content": "",
                "tool_calls": [{
                    "id": format!("c{index}"),
                    "type": "function",
                    "function": {
                        "name": "write",
                        "arguments": json!({
                            "path": format!("f{index}.txt"),
                            "content": "x".repeat(1000)
                        }).to_string()
                    }
                }]
            }));
            history.push(json!({
                "role": "tool",
                "tool_call_id": format!("c{index}"),
                "content": "escrito"
            }));
        }
        let before = history_tokens(&history);
        let report = prune_stale_tool_outputs(&mut history, 2, 400);
        assert_eq!(report.pruned_tool_calls, 2);
        assert_eq!(report.tokens_before, before);
        assert!(report.tokens_after < before);
        let args: Vec<&str> = history
            .iter()
            .filter(|message| role_of(message) == "assistant")
            .filter_map(|message| {
                message
                    .pointer("/tool_calls/0/function/arguments")
                    .and_then(|value| value.as_str())
            })
            .collect();
        assert_eq!(args[0], PRUNED_CALL_ARGUMENTS);
        assert_eq!(args[1], PRUNED_CALL_ARGUMENTS);
        assert!(args[2].contains("f2.txt"));
        assert!(args[3].contains("f3.txt"));
        // Idempotente en una segunda pasada.
        assert_eq!(
            prune_stale_tool_outputs(&mut history, 2, 400).pruned_tool_calls,
            0
        );
    }

    #[test]
    fn resumen_conserva_ultimos_archivos_y_el_plan_todo() {
        let removed = vec![
            msg("user", "trabaja en el proyecto"),
            json!({
                "role": "assistant",
                "content": "",
                "tool_calls": [{
                    "id": "c1",
                    "type": "function",
                    "function": {"name": "edit", "arguments": "{\"path\":\"src/viejo.rs\"}"}
                }]
            }),
            json!({
                "role": "assistant",
                "content": "",
                "tool_calls": [{
                    "id": "c2",
                    "type": "function",
                    "function": {"name": "edit", "arguments": "{\"path\":\"src/nuevo.rs\"}"}
                }]
            }),
            json!({
                "role": "tool",
                "tool_call_id": "c2",
                "content": "Plan actualizado: 1/2 (en curso: portar contexto)"
            }),
        ];
        let summary = compaction_summary(&removed);
        assert!(summary.starts_with(SUMMARY_PREFIX));
        assert!(summary.contains("src/viejo.rs"));
        assert!(summary.contains("src/nuevo.rs"));
        assert!(summary.contains("Plan de tareas:"));
        assert!(summary.contains("portar contexto"));
    }
}
