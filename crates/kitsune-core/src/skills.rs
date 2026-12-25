//! Skills del proyecto (H5): carga desde `.kitsune/skills/*.md`,
//! `.kitsune/skills/<nombre>/SKILL.md`, `.claude/skills/*/SKILL.md` y
//! `SKILL.md` en la raíz, con catálogo compacto para el prompt
//! (nombre + resumen ≤84 chars).
//!
//! Formato compatible con agent skills:
//!
//! ```markdown
//! ---
//! name: blood-tools
//! description: Usar la suite Blood verificada antes que coreutils
//! ---
//! # ...
//! ```

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const MAX_SKILL_DEPTH: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    pub summary: String,
    pub path: PathBuf,
}

/// Recorta el resumen a 84 caracteres con elipsis.
pub fn compact_summary(text: &str) -> String {
    let clean: String = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
        .chars()
        .take(84)
        .collect();
    if clean.chars().count() >= 84 {
        format!("{}…", clean.chars().take(83).collect::<String>())
    } else {
        clean
    }
}

/// Extrae un bloque de frontmatter YAML simple (`clave: valor`) al inicio.
/// Devuelve (mapa, texto restante). Si no hay frontmatter, el mapa queda vacío.
fn split_frontmatter(raw: &str) -> (BTreeMap<String, String>, &str) {
    let mut map = BTreeMap::new();
    let mut lines = raw.split_inclusive('\n');
    let Some(first) = lines.next() else {
        return (map, raw);
    };
    if first.trim() != "---" {
        return (map, raw);
    }
    let mut offset = first.len();
    let mut closed = false;
    for line in lines {
        offset += line.len();
        let trimmed = line.trim();
        if trimmed == "---" {
            closed = true;
            break;
        }
        if let Some((key, value)) = trimmed.split_once(':') {
            let key = key.trim().to_ascii_lowercase();
            let value = value
                .trim()
                .trim_matches(|c| c == '"' || c == '\'')
                .to_string();
            if !key.is_empty() && !value.is_empty() {
                map.insert(key, value);
            }
        }
    }
    if !closed {
        return (BTreeMap::new(), raw);
    }
    let rest = raw.get(offset..).unwrap_or("");
    (map, rest)
}

/// Resumen legible de una skill: frontmatter `description`, o primer título /
/// primera línea no vacía del cuerpo.
fn skill_summary(raw: &str) -> (Option<String>, String) {
    let (meta, body) = split_frontmatter(raw);
    let name = meta.get("name").cloned();
    let summary = if let Some(description) = meta.get("description") {
        description.clone()
    } else {
        body.lines()
            .map(|line| line.trim())
            .find(|line| !line.is_empty())
            .map(|line| line.trim_start_matches('#').trim())
            .unwrap_or("")
            .to_string()
    };
    (name, compact_summary(&summary))
}

fn collect_markdown(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > MAX_SKILL_DEPTH {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            !path
                .components()
                .any(|component| component.as_os_str() == "archive")
        })
        .collect();
    paths.sort();
    for path in paths {
        if path.is_dir() {
            collect_markdown(&path, depth + 1, out);
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("md") {
            out.push(path);
        }
    }
}

fn skill_from_file(root: &Path, path: &Path) -> Option<Skill> {
    let raw = std::fs::read_to_string(path).ok()?;
    let (front_name, summary) = skill_summary(&raw);
    let file_stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("skill");
    let is_skill_file = file_stem.eq_ignore_ascii_case("skill");
    let parent = path.parent();
    let parent_name = parent
        .and_then(|dir| dir.file_name())
        .and_then(|name| name.to_str())
        .unwrap_or("");
    let generic_parent = parent == Some(root)
        || parent == Some(root.join(".kitsune").as_path())
        || parent == Some(root.join(".kitsune").join("skills").as_path())
        || parent_name.eq_ignore_ascii_case("skills")
        || parent_name.starts_with('.');
    let fallback_name = if is_skill_file && !generic_parent {
        parent_name.to_string()
    } else {
        file_stem.to_string()
    };
    let name = front_name
        .filter(|name| !name.trim().is_empty())
        .unwrap_or(fallback_name);
    Some(Skill {
        name,
        summary,
        path: path.to_path_buf(),
    })
}

/// Carga las skills del proyecto (`.kitsune/skills`, `.claude/skills` y
/// `SKILL.md` raíz), ordenadas por nombre y sin duplicados.
pub fn load_skills(root: &Path) -> Vec<Skill> {
    let mut files: Vec<PathBuf> = Vec::new();
    collect_markdown(&root.join(".kitsune").join("skills"), 0, &mut files);
    collect_markdown(&root.join(".claude").join("skills"), 0, &mut files);
    for direct in [
        root.join("SKILL.md"),
        root.join(".kitsune").join("SKILL.md"),
        root.join(".kitsune").join("skills").join("SKILL.md"),
    ] {
        if direct.is_file() {
            files.push(direct);
        }
    }
    let mut by_name: BTreeMap<String, Skill> = BTreeMap::new();
    // Prioridad: `.kitsune/skills` primero, luego `.claude/skills`, luego root.
    for file in files {
        if let Some(skill) = skill_from_file(root, &file) {
            by_name.entry(skill.name.clone()).or_insert(skill);
        }
    }
    by_name.into_values().collect()
}

/// Busca una skill cargada por nombre y devuelve su ruta y contenido.
pub fn read_skill(root: &Path, name: &str) -> Option<(PathBuf, String)> {
    let wanted = name.trim().to_ascii_lowercase();
    for skill in load_skills(root) {
        if skill.name.to_ascii_lowercase() == wanted {
            let raw = std::fs::read_to_string(&skill.path).ok()?;
            return Some((skill.path, raw));
        }
    }
    None
}

/// Catálogo compacto: `` `nombre` — resumen `` por línea.
pub fn catalog_prompt(skills: &[Skill]) -> String {
    skills
        .iter()
        .map(|s| format!("`{}` — {}", s.name, s.summary))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "kitsune-v2-skills-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn carga_y_catalogo() {
        let root = temp_root("basico");
        let dir = root.join(".kitsune").join("skills");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("blood.md"),
            "# Usar herramientas Blood\n\nDetalles largos",
        )
        .unwrap();
        std::fs::write(dir.join("slint.md"), "# Interfaz con Slint\n").unwrap();
        std::fs::write(dir.join("ignorar.txt"), "no es skill").unwrap();
        let skills = load_skills(&root);
        assert_eq!(skills.len(), 2);
        assert_eq!(skills[0].name, "blood");
        let prompt = catalog_prompt(&skills);
        assert!(prompt.contains("`blood` — Usar herramientas Blood"));
        assert!(prompt.contains("`slint` — Interfaz con Slint"));
        assert!(compact_summary(&"x".repeat(200)).chars().count() <= 84);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn carga_skill_md_con_frontmatter() {
        let root = temp_root("skillmd");
        let dir = root.join(".kitsune/skills/revisar-pr");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            "---\nname: revisar-pr\ndescription: Revisa un PR y resume riesgos\n---\n# Cuerpo\n",
        )
        .unwrap();
        std::fs::write(
            root.join("SKILL.md"),
            "# Raíz\n\nInstrucciones generales de la skill raíz.",
        )
        .unwrap();
        let claude = root.join(".claude/skills/despliegue");
        std::fs::create_dir_all(&claude).unwrap();
        std::fs::write(
            claude.join("SKILL.md"),
            "---\nname: despliegue\ndescription: Publica con checks previos\n---\n",
        )
        .unwrap();
        let skills = load_skills(&root);
        let names: Vec<&str> = skills.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["SKILL", "despliegue", "revisar-pr"]);
        let revisar = skills.iter().find(|s| s.name == "revisar-pr").unwrap();
        assert_eq!(revisar.summary, "Revisa un PR y resume riesgos");
        let raiz = skills.iter().find(|s| s.name == "SKILL").unwrap();
        assert!(raiz.summary.contains("Raíz"));
        let (_, body) = read_skill(&root, "REVISAR-PR").unwrap();
        assert!(body.contains("Revisa un PR"));
        assert!(read_skill(&root, "inexistente").is_none());
        let _ = std::fs::remove_dir_all(&root);
    }
}
