//! Handoff determinista de sesión (inspirado en OMP `/handoff`, la continuidad
//! de memoria de Claude/Hermes y la evidencia de Gentle-AI).
//!
//! Genera un documento Markdown autocontenido sin gastar tokens de LLM:
//! objetivo reciente, archivos tocados, evidencia de herramientas, memoria,
//! skills, plan y próximos pasos. Sirve para continuar en otra sesión/modelo
//! o para compartir contexto con el equipo.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::context::{context_breakdown, history_tokens};
use crate::skills;
use crate::tools::canonical_tool_name;

fn role_of(message: &Value) -> &str {
    message
        .get("role")
        .and_then(|value| value.as_str())
        .unwrap_or("")
}

fn content_of(message: &Value) -> &str {
    message
        .get("content")
        .and_then(|value| value.as_str())
        .unwrap_or("")
}

fn short(text: &str, max: usize) -> String {
    let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.chars().count() <= max {
        normalized
    } else {
        format!("{}…", normalized.chars().take(max).collect::<String>())
    }
}

/// Extrae las rutas de archivo mencionadas en llamadas write/edit del historial.
pub fn files_touched(history: &[Value]) -> Vec<String> {
    let mut files: Vec<String> = Vec::new();
    for message in history {
        let Some(calls) = message.get("tool_calls").and_then(|value| value.as_array()) else {
            continue;
        };
        for call in calls {
            let name = call
                .pointer("/function/name")
                .and_then(|value| value.as_str())
                .unwrap_or("");
            if !matches!(canonical_tool_name(name), "write" | "edit") {
                continue;
            }
            let raw_args = call.pointer("/function/arguments");
            let parsed: Option<Value> = match raw_args {
                Some(Value::String(text)) => serde_json::from_str::<Value>(text).ok(),
                Some(value) if value.is_object() => Some(value.clone()),
                _ => None,
            };
            let Some(parsed) = parsed else {
                continue;
            };
            if let Some(path) = parsed
                .get("path")
                .or_else(|| parsed.get("file"))
                .and_then(|value| value.as_str())
            {
                let path = path.trim().to_string();
                if !path.is_empty() && !files.contains(&path) {
                    files.push(path);
                }
            }
        }
    }
    files
}

/// Construye el documento de handoff a partir del estado de la sesión.
pub fn build_handoff(
    root: &Path,
    session_id: &str,
    history: &[Value],
    memories: &[String],
    todos: &[String],
) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    let breakdown = context_breakdown(history, 0);
    let tokens = history_tokens(history);
    let mut out = String::new();
    out.push_str(&format!("# Handoff Kitsune · {session_id}\n\n"));
    out.push_str(&format!(
        "- Workspace: `{}`\n- Generado (epoch UTC): {now}\n- Contexto estimado: {tokens} tokens (sistema {}, usuario {}, asistente {}, herramientas {}, resumen {})\n\n",
        root.display(),
        breakdown.system,
        breakdown.user,
        breakdown.assistant,
        breakdown.tool,
        breakdown.summary
    ));

    out.push_str("## Objetivo reciente\n\n");
    let prompts: Vec<&str> = history
        .iter()
        .filter(|message| role_of(message) == "user")
        .map(content_of)
        .filter(|text| !text.trim().is_empty() && !text.starts_with("[Resumen de contexto"))
        .collect();
    if prompts.is_empty() {
        out.push_str("- (sin peticiones registradas)\n");
    } else {
        for prompt in prompts.iter().rev().take(4).rev() {
            out.push_str(&format!("- {}\n", short(prompt, 260)));
        }
    }
    out.push('\n');

    let last_assistant = history
        .iter()
        .rev()
        .filter(|message| role_of(message) == "assistant")
        .map(content_of)
        .find(|text| !text.trim().is_empty());
    out.push_str("## Último estado del asistente\n\n");
    if let Some(text) = last_assistant {
        out.push_str(&format!("{}\n\n", short(text, 700)));
    } else {
        out.push_str("(sin respuesta todavía)\n\n");
    }

    let touched = files_touched(history);
    out.push_str("## Archivos tocados\n\n");
    if touched.is_empty() {
        out.push_str("- (ninguno)\n");
    } else {
        for path in touched {
            out.push_str(&format!("- `{path}`\n"));
        }
    }
    out.push('\n');

    let tool_results = history
        .iter()
        .filter(|message| role_of(message) == "tool")
        .count();
    out.push_str("## Evidencia de herramientas\n\n");
    out.push_str(&format!(
        "- Mensajes de herramienta en el historial: {tool_results}\n- Antes de cerrar, verifica el árbol con `git status`/`git diff` y ejecuta las comprobaciones del proyecto.\n\n"
    ));

    out.push_str("## Memoria curada\n\n");
    if memories.is_empty() {
        out.push_str("- (sin recuerdos)\n");
    } else {
        for memory in memories.iter().take(12) {
            out.push_str(&format!("- {}\n", short(memory, 220)));
        }
    }
    out.push('\n');

    let skill_list = skills::load_skills(root);
    out.push_str("## Skills del proyecto\n\n");
    if skill_list.is_empty() {
        out.push_str("- (sin skills)\n");
    } else {
        for skill in skill_list {
            out.push_str(&format!(
                "- `{}` — {}\n",
                skill.name,
                short(&skill.summary, 140)
            ));
        }
    }
    out.push('\n');

    out.push_str("## Plan / próximos pasos\n\n");
    if todos.is_empty() {
        out.push_str("- Revisar el objetivo reciente y continuar desde el último estado.\n");
    } else {
        for todo in todos {
            out.push_str(&format!("- {}\n", short(todo, 220)));
        }
    }
    out.push('\n');

    out.push_str("## Instrucciones para reanudar\n\n");
    out.push_str(
        "1. Lee este handoff y las instrucciones del proyecto (`AGENTS.md`/`CLAUDE.md`/skills).\n",
    );
    out.push_str("2. Verifica el estado real del workspace; no asumas que los cambios descritos siguen aplicados.\n");
    out.push_str("3. Continúa desde el objetivo reciente, pide solo la decisión mínima si falta información y aporta evidencia al cerrar.\n");
    out
}

fn sanitize_session(session_id: &str) -> String {
    let cleaned: String = session_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let cleaned: String = cleaned.trim_matches('.').chars().take(80).collect();
    let cleaned = cleaned.replace("..", "_").trim_matches('.').to_string();
    if cleaned.is_empty() {
        "sesion".to_string()
    } else {
        cleaned
    }
}

/// Ruta relativa del handoff dentro del workspace.
pub fn handoff_relative_path(session_id: &str) -> String {
    format!(".kitsune/handoffs/{}.md", sanitize_session(session_id))
}

/// Guarda el handoff en `.kitsune/handoffs/<sesión>.md` y devuelve la ruta.
pub fn save_handoff(root: &Path, session_id: &str, content: &str) -> Result<PathBuf, String> {
    let path = root.join(handoff_relative_path(session_id));
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("no se pudo crear {}: {error}", parent.display()))?;
    }
    std::fs::write(&path, content)
        .map_err(|error| format!("no se pudo escribir {}: {error}", path.display()))?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn handoff_incluye_objetivo_archivos_y_pasos() {
        let root = std::env::temp_dir().join(format!(
            "kitsune-handoff-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(root.join(".kitsune").join("skills")).unwrap();
        std::fs::write(
            root.join(".kitsune").join("skills").join("rust.md"),
            "# Rust\nUsa cargo test",
        )
        .unwrap();
        let history = vec![
            json!({"role": "system", "content": "sistema"}),
            json!({"role": "user", "content": "Implementa la feature X"}),
            json!({
                "role": "assistant",
                "content": "Voy a editarlo",
                "tool_calls": [{
                    "id": "c1",
                    "type": "function",
                    "function": {"name": "edit", "arguments": "{\"path\":\"src/lib.rs\"}"}
                }]
            }),
            json!({"role": "tool", "tool_call_id": "c1", "content": "ok"}),
            json!({"role": "assistant", "content": "Cambio aplicado"}),
        ];
        let doc = build_handoff(
            &root,
            "sesion/demo 1",
            &history,
            &["[proyecto] usar Rust 2021".to_string()],
            &["[in_progress] Verificar tests".to_string()],
        );
        assert!(doc.contains("# Handoff Kitsune · sesion/demo 1"));
        assert!(doc.contains("Implementa la feature X"));
        assert!(doc.contains("`src/lib.rs`"));
        assert!(doc.contains("usar Rust 2021"));
        assert!(doc.contains("`rust`"));
        assert!(doc.contains("Verificar tests"));
        assert!(doc.contains("Contrato") || doc.contains("evidencia"));
        let path = save_handoff(&root, "sesion/demo 1", &doc).unwrap();
        assert!(path.exists());
        assert!(path.ends_with(".kitsune/handoffs/sesion_demo_1.md"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn extrae_archivos_tocados_unicos() {
        let history = vec![
            json!({
                "role": "assistant",
                "content": "",
                "tool_calls": [
                    {"id": "1", "type": "function", "function": {"name": "write", "arguments": "{\"path\":\"a.rs\"}"}},
                    {"id": "2", "type": "function", "function": {"name": "edit_file", "arguments": "{\"path\":\"a.rs\"}"}},
                    {"id": "3", "type": "function", "function": {"name": "edit", "arguments": "{\"path\":\"b.slint\"}"}},
                    {"id": "4", "type": "function", "function": {"name": "read", "arguments": "{\"path\":\"c.md\"}"}}
                ]
            }),
            json!({"role": "assistant", "content": "", "tool_calls": [{"id": "5", "type": "function", "function": {"name": "write", "arguments": "not-json"}}]}),
        ];
        assert_eq!(files_touched(&history), vec!["a.rs", "b.slint"]);
    }

    #[test]
    fn extrae_archivos_con_argumentos_objeto() {
        let history = vec![json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [{
                "id": "1",
                "type": "function",
                "function": {"name": "write_file", "arguments": {"file": "  src/obj.rs  "}}
            }]
        })];
        assert_eq!(files_touched(&history), vec!["src/obj.rs"]);
    }

    #[test]
    fn ruta_de_handoff_sanea_travesia_y_longitud() {
        let path = handoff_relative_path("../fuera/../x");
        assert!(path.starts_with(".kitsune/handoffs/"));
        assert!(!path.contains(".."));
        assert!(!path.contains('/') || path.matches('/').count() == 2);
        let long = "a".repeat(500);
        let relative = handoff_relative_path(&long);
        let name = relative.rsplit('/').next().unwrap_or("");
        assert!(name.ends_with(".md"));
        assert!(name.chars().count() <= 83);
        assert_eq!(handoff_relative_path("..."), ".kitsune/handoffs/sesion.md");
    }
}
