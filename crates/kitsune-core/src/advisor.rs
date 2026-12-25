//! Advisor de contexto (H3): reúne en un bloque breve el estado del proyecto
//! que el agente debe tener presente antes de actuar: POD orientativo,
//! memoria curada, skills y reglas del proyecto.
//!
//! Es determinista y acotado por caracteres; no llama al LLM ni toca claves.

use std::path::Path;

use crate::learning;
use crate::memory::Store;
use crate::pod;
use crate::skills;

/// Presupuesto por defecto en caracteres para el bloque de contexto.
pub const DEFAULT_ADVISOR_BUDGET_CHARS: usize = 6000;

/// Archivos de instrucciones del proyecto que se inyectan en el contexto,
/// en orden de prioridad (se incluyen los que existan).
pub const PROJECT_INSTRUCTION_FILES: &[&str] = &[
    "AGENTS.md",
    "KITSUNE.md",
    "CLAUDE.md",
    ".kitsune/AGENTS.md",
    ".kitsune/INSTRUCTIONS.md",
];

/// Carga las instrucciones persistentes del proyecto (AGENTS.md, KITSUNE.md,
/// CLAUDE.md y variantes en `.kitsune/`), acotadas a `max_chars`.
pub fn load_project_instructions(root: &Path, max_chars: usize) -> Option<(String, String)> {
    let mut labels: Vec<String> = Vec::new();
    let mut body = String::new();
    for relative in PROJECT_INSTRUCTION_FILES {
        let path = root.join(relative);
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let text = raw.trim();
        if text.is_empty() {
            continue;
        }
        if !body.is_empty() {
            body.push_str("\n\n");
        }
        body.push_str(&format!("--- {relative} ---\n{text}"));
        labels.push((*relative).to_string());
    }
    if labels.is_empty() {
        return None;
    }
    let body: String = body.chars().take(max_chars.max(200)).collect();
    Some((labels.join(", "), body))
}

fn memory_tokens(text: &str) -> std::collections::HashSet<String> {
    text.split(|c: char| !c.is_alphanumeric() && c != '_')
        .map(str::to_lowercase)
        .filter(|token| token.chars().count() >= 3)
        .collect()
}

/// Recuerdos curados (ámbito proyecto/global) ordenados por relevancia al
/// objetivo (solape de palabras) y, a igualdad, los más recientes primero.
pub fn memory_lines_for(store: &Store, objective: &str, limit: usize) -> Vec<String> {
    let objective_tokens = memory_tokens(objective);
    let mut entries: Vec<_> = store
        .list_memories(None)
        .unwrap_or_default()
        .into_iter()
        .filter(|entry| entry.scope == "proyecto" || entry.scope == "global")
        .collect();
    if !objective_tokens.is_empty() {
        let score = |text: &str| -> usize {
            memory_tokens(text)
                .iter()
                .filter(|token| objective_tokens.contains(*token))
                .count()
        };
        entries.sort_by(|a, b| {
            score(&b.text)
                .cmp(&score(&a.text))
                .then_with(|| b.id.cmp(&a.id))
        });
    } else {
        entries.sort_by_key(|entry| std::cmp::Reverse(entry.id));
    }
    entries
        .into_iter()
        .take(limit)
        .map(|entry| {
            let text: String = entry.text.split_whitespace().collect::<Vec<_>>().join(" ");
            let short: String = text.chars().take(240).collect();
            if text.chars().count() > 240 {
                format!("[{}] {short}…", entry.scope)
            } else {
                format!("[{}] {short}", entry.scope)
            }
        })
        .collect()
}

/// Recuerdos curados, los más recientes primero (ámbito proyecto/global).
pub fn memory_lines(store: &Store, limit: usize) -> Vec<String> {
    memory_lines_for(store, "", limit)
}

/// Compone el contexto del proyecto para el prompt (≤ `budget_chars`).
/// `pod_enabled = false` omite la sección POD orientativa.
pub fn compose_context(
    root: &Path,
    objective: &str,
    store: Option<&Store>,
    budget_chars: usize,
    pod_enabled: bool,
) -> String {
    let budget = budget_chars.max(600);
    let mut sections: Vec<String> = Vec::new();

    if let Some((labels, instructions)) = load_project_instructions(root, (budget * 2 / 3).max(400))
    {
        sections.push(format!(
            "Instrucciones del proyecto ({labels}); respétalas salvo que el usuario indique lo contrario:\n{instructions}"
        ));
    }

    if pod_enabled {
        let contract = pod::build_contract(root, objective, 0, false);
        sections.push(format!(
            "POD orientativo: nivel {} · checks sugeridos: {}. Pide aclaraciones con `question` si faltan datos y usa `subagent`/`orchestrate` (solo lectura) para explorar en paralelo.",
            contract.level,
            contract.checks.join(", ")
        ));
    }

    if let Some(store) = store {
        let memories = memory_lines_for(store, objective, 12);
        if !memories.is_empty() {
            sections.push(format!(
                "Memoria curada (respétala salvo que el usuario indique lo contrario):\n{}",
                memories.join("\n")
            ));
        }
    }

    let skills = skills::load_skills(root);
    if !skills.is_empty() {
        sections.push(format!(
            "Skills del proyecto (`.kitsune/skills/*.md`, `SKILL.md`; cárgalas con read si aplican):\n{}",
            skills::catalog_prompt(&skills)
        ));
    }

    let rules = learning::load_rules(root);
    if !rules.is_empty() {
        sections.push(format!(
            "Reglas del proyecto:\n{}",
            learning::rules_prompt(&rules)
        ));
    }

    let mut out = String::new();
    for section in sections {
        if out.is_empty() {
            if section.chars().count() > budget {
                out.push_str(&section.chars().take(budget).collect::<String>());
                break;
            }
            out.push_str(&section);
            continue;
        }
        let used = out.chars().count() + 2;
        if used >= budget {
            break;
        }
        let remaining = budget - used;
        if section.chars().count() <= remaining {
            out.push_str("\n\n");
            out.push_str(&section);
        } else if remaining > 80 {
            out.push_str("\n\n");
            out.push_str(&section.chars().take(remaining).collect::<String>());
            break;
        } else {
            break;
        }
    }
    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Paths;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kitsune-v2-advisor-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn incluye_pod_memoria_skills_y_reglas() {
        let root = temp_root("todo");
        std::fs::create_dir_all(root.join(".kitsune").join("skills")).unwrap();
        std::fs::write(
            root.join(".kitsune/skills/blood.md"),
            "# Usar tools Blood\n\nDetalles",
        )
        .unwrap();
        std::fs::create_dir_all(root.join(".kitsune").join("rules")).unwrap();
        std::fs::write(
            root.join(".kitsune/rules/estilo.md"),
            "Responde en español y breve.",
        )
        .unwrap();
        std::fs::write(root.join("Cargo.toml"), "[workspace]").unwrap();
        let paths = Paths::from_home(&root);
        let store = Store::open(&paths.db_path()).unwrap();
        store
            .add_memory("proyecto", "Preferir Blood sobre coreutils")
            .unwrap();
        store
            .add_memory("sesion-temporal", "no debe salir")
            .unwrap();

        let context = compose_context(&root, "implementa el login", Some(&store), 4000, true);
        assert!(context.contains("nivel 1"));
        assert!(context.contains("cargo test --workspace"));
        assert!(context.contains("Preferir Blood sobre coreutils"));
        assert!(!context.contains("no debe salir"));
        assert!(context.contains("`blood` — Usar tools Blood"));
        assert!(context.contains("Responde en español y breve."));
        assert!(context.contains("question"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn incluye_instrucciones_de_agentes_del_proyecto() {
        let root = temp_root("agents");
        std::fs::write(
            root.join("AGENTS.md"),
            "# Reglas\n\nUsa siempre Blood para buscar y responde en español.",
        )
        .unwrap();
        std::fs::write(root.join("CLAUDE.md"), "Instrucción heredada de Claude.").unwrap();
        let context = compose_context(&root, "hola", None, 4000, true);
        assert!(context.contains("Instrucciones del proyecto"));
        assert!(context.contains("AGENTS.md"));
        assert!(context.contains("Usa siempre Blood para buscar"));
        assert!(context.contains("CLAUDE.md"));
        assert!(context.len() <= 4000);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn presupuesto_acota_la_salida_y_sin_store_funciona() {
        let root = temp_root("budget");
        std::fs::create_dir_all(root.join(".kitsune").join("rules")).unwrap();
        std::fs::write(root.join(".kitsune/rules/grande.md"), "z".repeat(5000)).unwrap();
        let context = compose_context(&root, "hola", None, 800, true);
        assert!(
            context.chars().count() <= 800,
            "len={}",
            context.chars().count()
        );
        assert!(context.contains("POD orientativo"));
        let small = compose_context(&root, "hola", None, 100, true);
        assert!(small.chars().count() <= 600);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn recuerdos_se_ordenan_por_relevancia_al_objetivo() {
        let root = temp_root("relevancia");
        let paths = Paths::from_home(&root);
        let store = Store::open(&paths.db_path()).unwrap();
        store
            .add_memory("proyecto", "Responder siempre en español")
            .unwrap();
        store
            .add_memory("proyecto", "Las búsquedas usan bgrep y Blood")
            .unwrap();
        store
            .add_memory("proyecto", "Slint se compila con slint-build")
            .unwrap();
        let lines = memory_lines_for(&store, "optimiza bgrep en las búsquedas", 1);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("bgrep"));
        let context = compose_context(
            &root,
            "optimiza bgrep en las búsquedas",
            Some(&store),
            4000,
            true,
        );
        assert!(context.contains("Las búsquedas usan bgrep y Blood"));
        // Sin objetivo, orden por recencia.
        let recent = memory_lines_for(&store, "", 1);
        assert!(recent[0].contains("Slint"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn sin_pod_omite_la_seccion_orientativa() {
        let root = temp_root("sin-pod");
        std::fs::write(root.join("Cargo.toml"), "[workspace]").unwrap();
        let with_pod = compose_context(&root, "implementa el login", None, 4000, true);
        assert!(with_pod.contains("POD orientativo"));
        let without_pod = compose_context(&root, "implementa el login", None, 4000, false);
        assert!(!without_pod.contains("POD orientativo"));
        assert!(!without_pod.contains("cargo check --workspace"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
