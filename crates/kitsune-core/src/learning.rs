//! Aprendizaje y curaduría (H5): memoria viva con consolidación y presupuesto,
//! reglas de proyecto (`.kitsune/rules/*.md`) y archivo de skills obsoletas.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::memory::{MemoryEntry, Store, StoreError};

/// Presupuesto por defecto de recuerdos guardados.
pub const DEFAULT_MEMORY_BUDGET: usize = 200;

/// Presupuesto de recuerdos: `KITSUNE_MEMORY_BUDGET` (10..=5000) o 200.
pub fn memory_budget_from_env() -> usize {
    std::env::var("KITSUNE_MEMORY_BUDGET")
        .ok()
        .and_then(|raw| raw.trim().parse::<usize>().ok())
        .map(|value| value.clamp(10, 5000))
        .unwrap_or(DEFAULT_MEMORY_BUDGET)
}

/// Resultado de consolidar la memoria curada.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ConsolidationReport {
    pub before: usize,
    pub after: usize,
    pub removed_duplicates: usize,
    pub removed_over_budget: usize,
}

/// Normaliza un recuerdo para comparar duplicados (minúsculas, espacios).
pub fn normalize_memory(text: &str) -> String {
    crate::memory::normalize_memory_text(text)
}

/// Consolida los recuerdos de la base: elimina duplicados normalizados y
/// recorta al presupuesto conservando los más recientes.
pub fn consolidate_store(
    store: &Store,
    scope: Option<&str>,
    budget: usize,
) -> Result<ConsolidationReport, StoreError> {
    let entries: Vec<MemoryEntry> = store.list_memories(scope)?;
    let before = entries.len();
    let mut seen: HashSet<String> = HashSet::new();
    let mut kept: Vec<MemoryEntry> = Vec::new();
    for entry in entries {
        let key = normalize_memory(&entry.text);
        if key.is_empty() || !seen.insert(key) {
            let _ = store.forget_memory(entry.id)?;
            continue;
        }
        kept.push(entry);
    }
    let removed_duplicates = before - kept.len();
    let mut removed_over_budget = 0usize;
    let budget = budget.max(1);
    if kept.len() > budget {
        let excess = kept.len() - budget;
        for entry in kept.iter().take(excess) {
            let _ = store.forget_memory(entry.id)?;
            removed_over_budget += 1;
        }
        kept.drain(..excess);
    }
    Ok(ConsolidationReport {
        before,
        after: kept.len(),
        removed_duplicates,
        removed_over_budget,
    })
}

/// Cura automáticamente la memoria cuando supera el presupuesto: deduplica y
/// recorta conservando los recuerdos más recientes, y registra el evento
/// `curacion-auto` en `learning_log`. Devuelve `None` si no hacía falta.
pub fn auto_curate_memory(store: &Store) -> Result<Option<ConsolidationReport>, StoreError> {
    let budget = memory_budget_from_env();
    if store.memory_count()? as usize <= budget {
        return Ok(None);
    }
    let report = consolidate_store(store, None, budget)?;
    let detail = format!(
        "memoria {}→{} (dup {}, presupuesto {}), automática",
        report.before, report.after, report.removed_duplicates, report.removed_over_budget
    );
    let _ = store.add_learning_event("curacion-auto", &detail);
    Ok(Some(report))
}

/// Documento de reglas del proyecto.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleDoc {
    pub name: String,
    pub body: String,
    pub path: PathBuf,
}

/// Carga `.kitsune/rules/*.md` ordenadas por nombre.
pub fn load_rules(root: &Path) -> Vec<RuleDoc> {
    let dir = root.join(".kitsune").join("rules");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut docs = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        let name = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("regla")
            .to_string();
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        docs.push(RuleDoc {
            name,
            body: raw.trim().to_string(),
            path,
        });
    }
    docs.sort_by(|a, b| a.name.cmp(&b.name));
    docs
}

/// Prompt compacto con las reglas del proyecto (máx. 2000 chars).
pub fn rules_prompt(rules: &[RuleDoc]) -> String {
    let mut out = String::new();
    for rule in rules {
        let snippet: String = rule.body.chars().take(400).collect();
        out.push_str(&format!("## Regla `{}`\n{snippet}\n\n", rule.name));
        if out.chars().count() > 2000 {
            break;
        }
    }
    out.trim_end().to_string()
}

/// Archiva una skill (la mueve a `.kitsune/archive/skills/`).
pub fn archive_skill(root: &Path, name: &str) -> Result<PathBuf, String> {
    let safe: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    if safe.is_empty() || safe != name {
        return Err(format!("nombre de skill no válido: {name}"));
    }
    let source = root
        .join(".kitsune")
        .join("skills")
        .join(format!("{safe}.md"));
    if !source.is_file() {
        return Err(format!("no existe la skill {safe}"));
    }
    let archive_dir = root.join(".kitsune").join("archive").join("skills");
    std::fs::create_dir_all(&archive_dir).map_err(|e| e.to_string())?;
    let stamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let target = archive_dir.join(format!("{safe}-{stamp}.md"));
    std::fs::rename(&source, &target).map_err(|e| e.to_string())?;
    Ok(target)
}

/// Estado visible de aprendizaje (memoria, skills, reglas, archivo).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct LearningStatus {
    pub memories: usize,
    pub memory_budget: usize,
    pub skills: Vec<String>,
    pub rules: Vec<String>,
    pub archived_skills: usize,
}

/// Lee el estado de aprendizaje del proyecto y la base.
pub fn learning_status(root: &Path, store: &Store, budget: usize) -> LearningStatus {
    let skills = crate::skills::load_skills(root)
        .into_iter()
        .map(|skill| skill.name)
        .collect();
    let rules = load_rules(root).into_iter().map(|rule| rule.name).collect();
    let archived_skills = std::fs::read_dir(root.join(".kitsune").join("archive").join("skills"))
        .map(|entries| entries.flatten().count())
        .unwrap_or(0);
    LearningStatus {
        memories: store.memory_count().unwrap_or(0) as usize,
        memory_budget: budget,
        skills,
        rules,
        archived_skills,
    }
}

/// Informe de una pasada de curación.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CurationReport {
    pub consolidation: ConsolidationReport,
    pub archived: Vec<String>,
}

/// Cura: consolida memoria, archiva skills sin tocar en `max_age_days` y
/// registra el evento en `learning_log`.
pub fn curate(
    root: &Path,
    store: &Store,
    budget: usize,
    max_age_days: u64,
) -> Result<CurationReport, String> {
    let consolidation = consolidate_store(store, None, budget).map_err(|e| e.to_string())?;
    let mut archived = Vec::new();
    let skills_dir = root.join(".kitsune").join("skills");
    if let Ok(entries) = std::fs::read_dir(&skills_dir) {
        let now = SystemTime::now();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("md") {
                continue;
            }
            let age_days = std::fs::metadata(&path)
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|modified| now.duration_since(modified).ok())
                .map(|age| age.as_secs() / 86_400)
                .unwrap_or(0);
            if max_age_days > 0 && age_days >= max_age_days {
                if let Some(name) = path.file_stem().and_then(|s| s.to_str()) {
                    if archive_skill(root, name).is_ok() {
                        archived.push(name.to_string());
                    }
                }
            }
        }
    }
    let detail = format!(
        "memoria {}→{} (dup {}, presupuesto {}), archivadas {}",
        consolidation.before,
        consolidation.after,
        consolidation.removed_duplicates,
        consolidation.removed_over_budget,
        archived.len()
    );
    let _ = store.add_learning_event("curacion", &detail);
    Ok(CurationReport {
        consolidation,
        archived,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Paths;

    fn temp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kitsune-v2-learning-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn consolida_duplicados_y_presupuesto() {
        let root = temp("consolida");
        let paths = Paths::from_home(&root);
        let store = Store::open(&paths.db_path()).unwrap();
        store.add_memory("proyecto", "Usar Slint 1.19").unwrap();
        store.add_memory("proyecto", "usar   slint 1.19").unwrap();
        store.add_memory("proyecto", "Preferir Blood").unwrap();
        store
            .add_memory("proyecto", "Responder en español")
            .unwrap();
        let report = consolidate_store(&store, None, 2).unwrap();
        assert_eq!(report.before, 4);
        assert_eq!(report.removed_duplicates, 1);
        assert_eq!(report.removed_over_budget, 1);
        assert_eq!(report.after, 2);
        let texts: Vec<String> = store
            .list_memories(None)
            .unwrap()
            .into_iter()
            .map(|entry| entry.text)
            .collect();
        assert!(texts.contains(&"Preferir Blood".to_string()));
        assert!(texts.contains(&"Responder en español".to_string()));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn auto_curacion_al_superar_presupuesto() {
        let root = temp("auto");
        let paths = Paths::from_home(&root);
        let store = Store::open(&paths.db_path()).unwrap();
        let budget = memory_budget_from_env();
        store.add_memory("proyecto", "uno").unwrap();
        assert!(auto_curate_memory(&store).unwrap().is_none());
        for index in 0..(budget + 3) {
            store
                .add_memory("proyecto", &format!("recuerdo {index}"))
                .unwrap();
        }
        store.add_memory("proyecto", "  RECUERDO   0 ").unwrap();
        let report = auto_curate_memory(&store).unwrap().expect("debe curar");
        assert_eq!(report.after, budget);
        assert_eq!(report.removed_duplicates, 1);
        assert_eq!(store.memory_count().unwrap() as usize, budget);
        let events = store.list_learning_events(1).unwrap();
        assert_eq!(events[0].action, "curacion-auto");
        // Los recuerdos conservados son los más recientes.
        let texts: Vec<String> = store
            .list_memories(Some("proyecto"))
            .unwrap()
            .into_iter()
            .map(|entry| entry.text)
            .collect();
        assert!(texts.contains(&format!("recuerdo {}", budget + 2)));
        assert!(!texts.contains(&"recuerdo 0".to_string()));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn reglas_skills_y_archivo() {
        let root = temp("reglas");
        std::fs::create_dir_all(root.join(".kitsune").join("rules")).unwrap();
        std::fs::write(
            root.join(".kitsune").join("rules").join("estilo.md"),
            "Responde breve.",
        )
        .unwrap();
        std::fs::create_dir_all(root.join(".kitsune").join("skills")).unwrap();
        std::fs::write(
            root.join(".kitsune").join("skills").join("rust.md"),
            "# Rust\n\nDetalles",
        )
        .unwrap();
        let rules = load_rules(&root);
        assert_eq!(rules.len(), 1);
        assert!(rules_prompt(&rules).contains("Responde breve."));
        let paths = Paths::from_home(&root);
        let store = Store::open(&paths.db_path()).unwrap();
        let status = learning_status(&root, &store, DEFAULT_MEMORY_BUDGET);
        assert_eq!(status.skills, vec!["rust".to_string()]);
        assert_eq!(status.rules, vec!["estilo".to_string()]);
        assert_eq!(status.archived_skills, 0);
        let archived = archive_skill(&root, "rust").unwrap();
        assert!(archived.is_file());
        assert!(archive_skill(&root, "rust").is_err());
        assert!(archive_skill(&root, "../secreto").is_err());
        let status = learning_status(&root, &store, DEFAULT_MEMORY_BUDGET);
        assert!(status.skills.is_empty());
        assert_eq!(status.archived_skills, 1);
        let report = curate(&root, &store, DEFAULT_MEMORY_BUDGET, 0).unwrap();
        assert_eq!(report.consolidation.after, 0);
        let events = store.list_learning_events(1).unwrap();
        assert_eq!(events[0].action, "curacion");
        let _ = std::fs::remove_dir_all(&root);
    }
}
