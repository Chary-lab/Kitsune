#![allow(dead_code)]

//! Evaluador automático del Data Flywheel: decide si un turno es apto para
//! entrenamiento y construye la trayectoria en formato chat plano.

use crate::agent::context::Message;
use crate::agent::events::StopReason;
use serde_json::Value;

#[derive(Clone, Debug)]
pub struct TurnSignals {
    /// El freno anti-bucle de 300 tokens saltó durante el stream.
    pub en_bucle: bool,
    pub iterations: u32,
    pub tool_calls: u32,
    pub distinct_tools: u32,
    /// Nº de resultados de herramienta con error (is_error).
    pub tool_errors: u32,
    /// Tras un error de herramienta hubo una llamada/verificación posterior correcta.
    pub recovered_from_error: bool,
    /// Nº de llamadas con argumentos JSON inválidos (parse_error).
    pub invalid_json_calls: u32,
    /// Alguna llamada JSON inválida quedó sin corregir (no hubo llamada válida posterior).
    pub invalid_json_uncorrected: bool,
    /// El usuario revirtió cambios desde la UI.
    pub user_reverted: bool,
    pub stop_reason: StopReason,
    pub verified: bool,
    /// Nº de verificaciones conocidas que terminaron bien (exit_code 0).
    pub verify_ok: u32,
    /// Nº de verificaciones conocidas que fallaron.
    pub verify_failed: u32,
    /// La última verificación ocurrió DESPUÉS de la última edición y salió con exit_code 0.
    pub final_verify_exit_zero: bool,
    /// Nº de veces que el LoopGuard avisó/bloqueó por repetición.
    pub guard_nudges: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Evaluation {
    pub approved: bool,
    pub reasons: Vec<String>,
}

/// Evalúa si la trayectoria del turno es apta para entrenamiento (sin clics manuales).
pub fn evaluate(s: &TurnSignals) -> Evaluation {
    let mut reasons: Vec<String> = Vec::new();

    if s.stop_reason != StopReason::Completed {
        reasons.push(format!(
            "motivo de parada no completado: {}",
            s.stop_reason.label()
        ));
    }
    if s.en_bucle {
        reasons.push("el freno anti-bucle saltó durante el stream".to_string());
    }
    if s.user_reverted {
        reasons.push("el usuario revirtió cambios desde la UI".to_string());
    }
    if s.invalid_json_calls > 0 && s.invalid_json_uncorrected {
        reasons.push("hubo llamadas con JSON inválido sin corregir".to_string());
    }
    if !s.verified {
        reasons.push("el turno no quedó verificado".to_string());
    }
    if !s.final_verify_exit_zero {
        reasons.push(
            "la verificación final tras la última edición no salió con exit_code 0".to_string(),
        );
    }
    if s.verify_ok == 0 {
        reasons.push("no hay verificaciones exitosas registradas".to_string());
    }
    if s.iterations < 2 {
        reasons.push(format!("tarea trivial: solo {} iteraciones", s.iterations));
    }
    if s.tool_calls < 2 {
        reasons.push(format!(
            "tarea trivial: solo {} llamadas a herramientas",
            s.tool_calls
        ));
    }

    // Caso "1 paso repetitivo": dos iteraciones como mucho, una sola herramienta
    // distinta y ninguna señal de fricción.
    let paso_repetitivo = s.iterations <= 2
        && s.distinct_tools <= 1
        && !s.recovered_from_error
        && s.invalid_json_calls == 0
        && s.guard_nudges == 0;
    if paso_repetitivo {
        reasons.push("paso repetitivo trivial: sin herramientas distintas ni fricción".to_string());
    }

    // Fricción real: debe cumplirse al menos una condición para aportar señal.
    let hay_friccion = s.iterations > 1
        || s.recovered_from_error
        || s.invalid_json_calls > 0
        || s.guard_nudges > 0
        || (s.tool_calls >= 3 && s.distinct_tools >= 2);
    if !hay_friccion {
        reasons.push("sin fricción real que aporte señal de entrenamiento".to_string());
    }

    Evaluation {
        approved: reasons.is_empty(),
        reasons,
    }
}

const MAX_SYSTEM_CHARS: usize = 8000;
const MAX_USER_CHARS: usize = 6000;
const MAX_TOOL_CHARS: usize = 3000;
const MAX_REASONING_CHARS: usize = 1500;

/// Recorta a `max` caracteres añadiendo `…` solo si excede.
fn recortar(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push('…');
    out
}

/// Envuelve el razonamiento en un bloque de etiquetas; si ya viene con
/// etiquetas `<think...>...</think...>`, conserva las etiquetas y recorta
/// únicamente el interior.
fn reasoning_block(reasoning: &str) -> String {
    let trimmed = reasoning.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.starts_with("<think") {
        if let Some(open_end) = trimmed.find('>') {
            let open = &trimmed[..=open_end];
            let rest = &trimmed[open_end + 1..];
            let lower = rest.to_ascii_lowercase();
            if let Some(close_pos) = lower.rfind("</think") {
                let close = &rest[close_pos..];
                if close.ends_with('>') {
                    let inner = &rest[..close_pos];
                    return format!(
                        "{open}{}{close}",
                        recortar(inner.trim(), MAX_REASONING_CHARS)
                    );
                }
            }
            return format!("{open}{}", recortar(rest.trim(), MAX_REASONING_CHARS));
        }
    }
    format!("<think>{}</think>", recortar(trimmed, MAX_REASONING_CHARS))
}

/// Construye la trayectoria de entrenamiento (formato chat plano, solo roles
/// system/user/assistant) a partir del prompt de sistema y los mensajes del turno.
/// Devuelve la lista `messages` (vacía si no hay nada aprovechable).
pub fn build_trajectory(system_prompt: &str, turn_messages: &[Message]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();

    let system = system_prompt.trim();
    if !system.is_empty() {
        out.push(serde_json::json!({
            "role": "system",
            "content": recortar(system, MAX_SYSTEM_CHARS),
        }));
    }

    for msg in turn_messages {
        match msg.role {
            crate::agent::context::Role::User => {
                let content = msg.content.trim();
                if content.is_empty() || content.starts_with("[Sistema]") {
                    continue;
                }
                let mut text = recortar(content, MAX_USER_CHARS);
                if !msg.attachments.is_empty() {
                    text.push_str(&format!("\n[adjuntos omitidos: {}]", msg.attachments.len()));
                }
                out.push(serde_json::json!({"role": "user", "content": text}));
            }
            crate::agent::context::Role::Tool => {
                let name = msg.tool_name.as_deref().unwrap_or("tool");
                let body = recortar(msg.content.trim(), MAX_TOOL_CHARS);
                let text = format!("[Resultado de la herramienta `{name}`]\n{body}");
                out.push(serde_json::json!({"role": "user", "content": text}));
            }
            crate::agent::context::Role::Assistant => {
                let mut text = String::new();
                if let Some(reasoning) = msg.reasoning.as_deref() {
                    if !reasoning.trim().is_empty() {
                        text.push_str(&reasoning_block(reasoning));
                        text.push('\n');
                    }
                }
                let content = recortar(msg.content.trim(), MAX_USER_CHARS);
                if !content.is_empty() {
                    text.push_str(&content);
                }
                for call in &msg.tool_calls {
                    let name_json = serde_json::to_string(&call.name)
                        .unwrap_or_else(|_| "\"tool\"".to_string());
                    let args_json = if serde_json::from_str::<Value>(&call.arguments).is_ok() {
                        call.arguments.clone()
                    } else {
                        serde_json::to_string(&call.arguments)
                            .unwrap_or_else(|_| "\"\"".to_string())
                    };
                    text.push_str(&format!(
                        "\n<tool_call>{{\"name\": {name_json}, \"arguments\": {args_json}}}</tool_call>"
                    ));
                }
                if text.trim().is_empty() {
                    continue;
                }
                out.push(serde_json::json!({"role": "assistant", "content": text}));
            }
        }
    }

    let has_user = out
        .iter()
        .any(|m| m.get("role").and_then(Value::as_str) == Some("user"));
    let ends_assistant = out
        .last()
        .and_then(|m| m.get("role"))
        .and_then(Value::as_str)
        == Some("assistant");
    if !has_user || !ends_assistant {
        return Vec::new();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::context::{Attachment, AttachmentKind, Message, ToolCall};

    fn base() -> TurnSignals {
        TurnSignals {
            en_bucle: false,
            iterations: 3,
            tool_calls: 3,
            distinct_tools: 2,
            tool_errors: 0,
            recovered_from_error: false,
            invalid_json_calls: 0,
            invalid_json_uncorrected: false,
            user_reverted: false,
            stop_reason: StopReason::Completed,
            verified: true,
            verify_ok: 1,
            verify_failed: 0,
            final_verify_exit_zero: true,
            guard_nudges: 0,
        }
    }

    #[test]
    fn aprueba_turno_completo_con_friccion() {
        let ev = evaluate(&base());
        assert!(ev.approved);
        assert!(ev.reasons.is_empty());
    }

    #[test]
    fn rechaza_por_motivo_de_parada() {
        let mut s = base();
        s.stop_reason = StopReason::MaxSteps;
        let ev = evaluate(&s);
        assert!(!ev.approved);
        assert!(ev.reasons.iter().any(|r| r.contains("parada")));
        for stop in [
            StopReason::CompletedUnverified,
            StopReason::Cancelled,
            StopReason::LoopBlocked,
            StopReason::BudgetExceeded,
            StopReason::ProviderError,
        ] {
            let mut s = base();
            s.stop_reason = stop;
            assert!(!evaluate(&s).approved, "debe rechazar {stop:?}");
        }
    }

    #[test]
    fn rechaza_en_bucle_y_revert() {
        let mut s = base();
        s.en_bucle = true;
        let ev = evaluate(&s);
        assert!(!ev.approved);
        assert!(ev.reasons.iter().any(|r| r.contains("bucle")));

        let mut s = base();
        s.user_reverted = true;
        let ev = evaluate(&s);
        assert!(!ev.approved);
        assert!(ev.reasons.iter().any(|r| r.contains("revirtió")));
    }

    #[test]
    fn rechaza_json_invalido_sin_corregir() {
        let mut s = base();
        s.invalid_json_calls = 1;
        s.invalid_json_uncorrected = true;
        let ev = evaluate(&s);
        assert!(!ev.approved);
        assert!(ev.reasons.iter().any(|r| r.contains("JSON")));
    }

    #[test]
    fn aprueba_json_invalido_corregido() {
        let mut s = base();
        s.iterations = 2;
        s.tool_calls = 2;
        s.distinct_tools = 1;
        s.invalid_json_calls = 1;
        s.invalid_json_uncorrected = false;
        let ev = evaluate(&s);
        assert!(ev.approved, "razones: {:?}", ev.reasons);
    }

    #[test]
    fn rechaza_verificacion_ausente_o_fallida() {
        let mut s = base();
        s.verified = false;
        assert!(!evaluate(&s).approved);

        let mut s = base();
        s.final_verify_exit_zero = false;
        assert!(!evaluate(&s).approved);

        let mut s = base();
        s.verify_ok = 0;
        assert!(!evaluate(&s).approved);

        // Un fallo intermedio seguido de una verificación final en verde es
        // exactamente la fricción que interesa entrenar: no se rechaza.
        let mut s = base();
        s.verify_failed = 1;
        s.verify_ok = 2;
        let ev = evaluate(&s);
        assert!(ev.approved, "razones: {:?}", ev.reasons);
    }

    #[test]
    fn rechaza_paso_trivial_y_paso_repetitivo() {
        let mut trivial = base();
        trivial.iterations = 1;
        trivial.tool_calls = 1;
        let ev = evaluate(&trivial);
        assert!(!ev.approved);
        assert!(ev.reasons.iter().any(|r| r.contains("trivial")));

        let mut repetitivo = base();
        repetitivo.iterations = 2;
        repetitivo.tool_calls = 2;
        repetitivo.distinct_tools = 1;
        repetitivo.recovered_from_error = false;
        repetitivo.invalid_json_calls = 0;
        repetitivo.guard_nudges = 0;
        let ev = evaluate(&repetitivo);
        assert!(!ev.approved);
        assert!(ev.reasons.iter().any(|r| r.contains("repetitivo")));
    }

    #[test]
    fn aprueba_friccion_por_recuperacion_de_error() {
        let mut s = base();
        s.iterations = 2;
        s.tool_calls = 2;
        s.distinct_tools = 1;
        s.tool_errors = 1;
        s.recovered_from_error = true;
        let ev = evaluate(&s);
        assert!(ev.approved, "razones: {:?}", ev.reasons);
        assert!(ev.reasons.is_empty());
    }

    #[test]
    fn aprueba_friccion_por_guard_nudges_o_varias_herramientas() {
        let mut s = base();
        s.iterations = 2;
        s.tool_calls = 2;
        s.distinct_tools = 1;
        s.guard_nudges = 1;
        assert!(evaluate(&s).approved);

        let mut s = base();
        s.iterations = 3;
        s.tool_calls = 3;
        s.distinct_tools = 2;
        assert!(evaluate(&s).approved);
    }

    #[test]
    fn build_trajectory_roles_y_reasoning() {
        let messages = vec![
            Message::user("hola"),
            Message::assistant("respuesta", Some("  pienso algo  ".to_string()), Vec::new()),
            Message::tool_named("c1", "read_file", "contenido leido"),
            Message::assistant("fin", None, Vec::new()),
        ];
        let out = build_trajectory("  eres kitsune  ", &messages);
        assert_eq!(out.len(), 5);
        assert_eq!(out[0]["role"].as_str(), Some("system"));
        assert_eq!(out[0]["content"].as_str(), Some("eres kitsune"));
        assert_eq!(out[1]["role"].as_str(), Some("user"));
        assert_eq!(out[1]["content"].as_str(), Some("hola"));
        assert_eq!(out[2]["role"].as_str(), Some("assistant"));
        let assistant = out[2]["content"].as_str().unwrap_or("");
        assert!(assistant.contains("<think>pienso algo</think>"));
        assert!(assistant.contains("respuesta"));
        assert_eq!(out[3]["role"].as_str(), Some("user"));
        let tool_msg = out[3]["content"].as_str().unwrap_or("");
        assert!(tool_msg.contains("[Resultado de la herramienta `read_file`]"));
        assert!(tool_msg.contains("contenido leido"));
        assert_eq!(out[4]["role"].as_str(), Some("assistant"));
        assert_eq!(out[4]["content"].as_str(), Some("fin"));
    }

    #[test]
    fn build_trajectory_renderiza_tool_calls() {
        let messages = vec![
            Message::user("lee el archivo"),
            Message::assistant(
                "",
                None,
                vec![
                    ToolCall {
                        id: "1".into(),
                        name: "read_file".into(),
                        arguments: "{\"path\":\"a.rs\"}".into(),
                    },
                    ToolCall {
                        id: "2".into(),
                        name: "roto".into(),
                        arguments: "{no-json".into(),
                    },
                ],
            ),
            Message::assistant("listo", None, Vec::new()),
        ];
        let out = build_trajectory("", &messages);
        assert_eq!(out.len(), 3);
        let content = out[1]["content"].as_str().unwrap_or("");
        assert!(content.contains("<tool_call>"));
        let start = content.find("<tool_call>").unwrap_or(0) + "<tool_call>".len();
        let end = content.find("</tool_call>").unwrap_or(content.len());
        let parsed: Value =
            serde_json::from_str(&content[start..end]).expect("tool_call JSON válido");
        assert_eq!(parsed["name"].as_str(), Some("read_file"));
        assert_eq!(parsed["arguments"]["path"].as_str(), Some("a.rs"));
        let rest = &content[end..];
        assert!(rest.contains("\"name\": \"roto\""));
        assert!(rest.contains("\"arguments\": \"{no-json\""));
    }

    #[test]
    fn build_trajectory_omite_sistema_y_valida_forma() {
        let messages = vec![
            Message::user("[Sistema] aviso interno"),
            Message::user("tarea real"),
            Message::assistant("hecho", None, Vec::new()),
        ];
        let out = build_trajectory("", &messages);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0]["role"].as_str(), Some("user"));
        assert_eq!(out[0]["content"].as_str(), Some("tarea real"));
        assert_eq!(out[1]["role"].as_str(), Some("assistant"));
        assert!(
            !serde_json::to_string(&out)
                .unwrap_or_default()
                .contains("[Sistema]")
        );

        // Si el último mensaje no es del asistente, no hay trayectoria aprovechable.
        let acaba_en_user = vec![
            Message::user("tarea"),
            Message::assistant("parcial", None, Vec::new()),
            Message::user("otra cosa"),
        ];
        assert!(build_trajectory("", &acaba_en_user).is_empty());

        // Sin ningún mensaje de usuario tampoco.
        let sin_user = vec![Message::assistant("solo", None, Vec::new())];
        assert!(build_trajectory("", &sin_user).is_empty());
    }

    #[test]
    fn build_trajectory_recorta_y_anota_adjuntos() {
        let largo = "a".repeat(9000);
        let mensajes = vec![
            Message::user_with_attachments(
                "mira esto",
                vec![Attachment {
                    kind: AttachmentKind::Image,
                    name: "foto.png".into(),
                    mime: "image/png".into(),
                    data_base64: "AAAA".into(),
                    size_bytes: 3,
                    path: None,
                }],
            ),
            Message::assistant(
                "ok",
                Some("<think_never_used>abc</think_never_used>".to_string()),
                Vec::new(),
            ),
        ];
        let out = build_trajectory(&largo, &mensajes);
        assert_eq!(out.len(), 3);
        let sys = out[0]["content"].as_str().unwrap_or("");
        assert!(sys.ends_with('…'));
        assert!(sys.chars().count() <= 8001);
        assert_eq!(
            out[1]["content"].as_str(),
            Some("mira esto\n[adjuntos omitidos: 1]")
        );
        let assistant = out[2]["content"].as_str().unwrap_or("");
        assert!(assistant.starts_with("<think_never_used>abc</think_never_used>\n"));
    }
}
