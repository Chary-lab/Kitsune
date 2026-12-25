//! Skills del proyecto y globales con frontmatter Markdown.
//!
//! Una skill es un archivo `.md` (normalmente `SKILL.md`) con un frontmatter
//! `---` que declara `name`, `description` y `when_to_use`. El catálogo se
//! inyecta en el prompt del agente y el cuerpo completo se carga bajo demanda
//! con [`read_skill`] para ahorrar contexto.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

/// Tamaño máximo admitido para un archivo de skill (64 KB).
pub const SKILL_MAX_BYTES: usize = 64 * 1024;
/// Límite de caracteres del cuerpo al guardar una skill.
pub const SKILL_MAX_BODY_CHARS: usize = 16_000;
/// Longitud máxima recomendada para `description`.
pub const SKILL_MAX_DESCRIPTION_CHARS: usize = 300;
/// Profundidad máxima de carpetas en los directorios de skills
/// (`.kitsune/skills`, `.skills`, `.claude/skills` y `state_dir/skills`).
pub const SKILL_MAX_DEPTH: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkillSource {
    Project,
    Global,
}

#[derive(Clone, Debug)]
pub struct SkillMeta {
    pub name: String,
    pub description: String,
    pub when_to_use: String,
    pub path: PathBuf,
    pub source: SkillSource,
    pub problems: Vec<String>,
}

impl SkillMeta {
    /// Una skill es bloqueante si no tiene nombre/descripción utilizables o si
    /// su frontmatter quedó sin cerrar.
    pub fn is_blocking(&self) -> bool {
        self.name.trim().is_empty()
            || self.description.trim().is_empty()
            || self
                .problems
                .iter()
                .any(|problem| problem == "frontmatter sin cerrar")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FrontmatterState {
    None,
    Closed,
    Unclosed,
}

fn strip_bom(raw: &str) -> &str {
    raw.strip_prefix('\u{feff}').unwrap_or(raw)
}

fn first_line(raw: &str) -> &str {
    match raw.find('\n') {
        Some(index) => &raw[..index],
        None => raw,
    }
}

fn clean_scalar(value: &str) -> String {
    let trimmed = value.trim();
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2 {
        let first = bytes[0];
        let last = bytes[bytes.len() - 1];
        if (first == b'"' && last == b'"') || (first == b'\'' && last == b'\'') {
            return trimmed[1..trimmed.len() - 1].to_string();
        }
    }
    trimmed.to_string()
}

fn split_frontmatter_internal(raw: &str) -> (BTreeMap<String, String>, &str, FrontmatterState) {
    let raw = strip_bom(raw);
    if first_line(raw).trim() != "---" {
        return (BTreeMap::new(), raw, FrontmatterState::None);
    }
    let Some(first_newline) = raw.find('\n') else {
        return (BTreeMap::new(), raw, FrontmatterState::Unclosed);
    };
    let mut map = BTreeMap::new();
    let mut offset = first_newline + 1;
    while offset < raw.len() {
        let rest = &raw[offset..];
        let (line_with_end, next_offset) = match rest.find('\n') {
            Some(index) => (&rest[..index], offset + index + 1),
            None => (rest, raw.len()),
        };
        let line = line_with_end.trim_end_matches('\r');
        if line.trim() == "---" {
            return (map, &raw[next_offset..], FrontmatterState::Closed);
        }
        if let Some((key, value)) = line.split_once(':') {
            let key = key.trim().to_ascii_lowercase();
            if !key.is_empty() {
                map.insert(key, clean_scalar(value));
            }
        }
        offset = next_offset;
    }
    // Sin línea de cierre: el frontmatter es inválido y se ignora por completo.
    (BTreeMap::new(), raw, FrontmatterState::Unclosed)
}

/// Separa el frontmatter (`clave: valor`) del cuerpo Markdown.
///
/// Acepta comillas simples o dobles envolviendo el valor, valores con `:` y
/// finales de línea CRLF. Si no hay frontmatter válido (ausente o sin cerrar)
/// devuelve un mapa vacío y el texto completo como cuerpo.
#[cfg(test)]
pub fn split_frontmatter(raw: &str) -> (BTreeMap<String, String>, &str) {
    let (map, body, state) = split_frontmatter_internal(raw);
    match state {
        FrontmatterState::Closed => (map, body.trim()),
        FrontmatterState::None | FrontmatterState::Unclosed => {
            (BTreeMap::new(), strip_bom(raw).trim())
        }
    }
}

fn collapse_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    text.chars().take(max_chars).collect()
}

/// Analiza el contenido crudo de una skill y devuelve sus metadatos y cuerpo.
pub fn parse_skill_content(
    raw: &str,
    name_hint: &str,
    path: &Path,
    source: SkillSource,
) -> (SkillMeta, String) {
    let (map, raw_body, state) = split_frontmatter_internal(raw);
    let mut problems: Vec<String> = Vec::new();

    if raw.len() > SKILL_MAX_BYTES {
        problems.push(format!(
            "archivo demasiado grande ({} bytes > 64 KB)",
            raw.len()
        ));
    }
    match state {
        FrontmatterState::None => problems.push("sin frontmatter".to_string()),
        FrontmatterState::Unclosed => problems.push("frontmatter sin cerrar".to_string()),
        FrontmatterState::Closed => {}
    }

    let fm_name = map
        .get("name")
        .map(|value| value.trim().to_string())
        .unwrap_or_default();
    let fm_description = map
        .get("description")
        .map(|value| value.trim().to_string())
        .unwrap_or_default();
    let fm_when = map
        .get("when_to_use")
        .map(|value| value.trim().to_string())
        .unwrap_or_default();

    if state == FrontmatterState::Closed {
        if fm_name.is_empty() {
            problems.push("falta `name` en el frontmatter".to_string());
        }
        if fm_description.is_empty() {
            problems.push("falta `description` en el frontmatter".to_string());
        } else if fm_description.chars().count() > SKILL_MAX_DESCRIPTION_CHARS {
            problems.push(format!(
                "description supera {} caracteres",
                SKILL_MAX_DESCRIPTION_CHARS
            ));
        }
        if fm_when.is_empty() {
            problems.push("falta `when_to_use` (recomendado)".to_string());
        }
    }

    let body_norm = raw_body.replace("\r\n", "\n").replace('\r', "\n");
    let body = body_norm.trim().to_string();
    if body.is_empty() {
        problems.push("body vacío".to_string());
    }

    let name = if fm_name.is_empty() {
        name_hint.trim().to_string()
    } else {
        fm_name
    };

    let fallback_description = body
        .lines()
        .map(|line| line.trim())
        .find(|line| !line.is_empty())
        .map(|line| truncate_chars(line.trim_start_matches('#').trim(), 120))
        .unwrap_or_default();
    let description = if fm_description.is_empty() {
        fallback_description
    } else {
        fm_description
    };
    let when_to_use = fm_when;

    (
        SkillMeta {
            name,
            description,
            when_to_use,
            path: path.to_path_buf(),
            source,
            problems,
        },
        body,
    )
}

fn name_hint_for(path: &Path) -> String {
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    if stem.eq_ignore_ascii_case("SKILL") {
        path.parent()
            .and_then(|parent| parent.file_name())
            .and_then(|name| name.to_str())
            .unwrap_or(stem)
            .to_string()
    } else {
        stem.to_string()
    }
}

fn is_markdown(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.eq_ignore_ascii_case("md"))
        .unwrap_or(false)
}

fn is_skill_md(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(|name| name.eq_ignore_ascii_case("SKILL.md"))
        .unwrap_or(false)
}

/// Qué archivos se aceptan al recorrer una carpeta de skills.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SkillFileFilter {
    /// Cualquier `.md` (`.kitsune/skills`, `.skills` y `state_dir/skills`).
    AnyMarkdown,
    /// Solo `SKILL.md` dentro de subcarpetas (`.claude/skills/<x>/SKILL.md` y
    /// subcarpetas con `SKILL.md`); no `.md` sueltos en la raíz de `.claude/skills`.
    SkillMdInSubdirs,
}

/// Recorre un directorio de skills hasta `max_depth` niveles (los archivos
/// directamente dentro de `dir` están en profundidad 1). Ignora enlaces
/// simbólicos y carpetas `archive`, `node_modules`, `target` y `.git`.
fn collect_skill_files(
    dir: &Path,
    depth: usize,
    max_depth: usize,
    filter: SkillFileFilter,
    out: &mut Vec<PathBuf>,
) {
    if depth > max_depth {
        return;
    }
    if let Ok(meta) = std::fs::symlink_metadata(dir)
        && meta.file_type().is_symlink()
    {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut children: Vec<(PathBuf, bool)> = Vec::new();
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        children.push((entry.path(), file_type.is_dir()));
    }
    children.sort_by(|a, b| a.0.cmp(&b.0));
    for (path, is_dir) in children {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if is_dir {
            let lower = name.to_ascii_lowercase();
            if matches!(
                lower.as_str(),
                "archive" | "node_modules" | "target" | ".git"
            ) {
                continue;
            }
            if depth < max_depth {
                collect_skill_files(&path, depth + 1, max_depth, filter, out);
            }
        } else {
            let include = match filter {
                SkillFileFilter::AnyMarkdown => is_markdown(&path),
                SkillFileFilter::SkillMdInSubdirs => depth >= 2 && is_skill_md(&path),
            };
            if include {
                out.push(path);
            }
        }
    }
}

/// Firma barata de un archivo para invalidar la caché de contenido sin leerlo.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileStamp {
    mtime: Option<SystemTime>,
    len: u64,
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = std::fs::metadata(path).ok()?;
    Some(FileStamp {
        mtime: meta.modified().ok(),
        len: meta.len(),
    })
}

type CachedSkill = (SkillMeta, String);
type SkillCacheKey = (PathBuf, bool);

fn skill_file_cache() -> &'static Mutex<HashMap<SkillCacheKey, (FileStamp, CachedSkill)>> {
    static CACHE: OnceLock<Mutex<HashMap<SkillCacheKey, (FileStamp, CachedSkill)>>> =
        OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Lee y parsea una skill cacheando el resultado por `(ruta, fuente, mtime, len)`.
fn load_skill_file(path: &Path, source: SkillSource) -> Option<CachedSkill> {
    let key = (path.to_path_buf(), matches!(source, SkillSource::Global));
    let Some(stamp) = file_stamp(path) else {
        let mut cache = skill_file_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.remove(&key);
        return None;
    };
    {
        let cache = skill_file_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some((cached_stamp, cached)) = cache.get(&key)
            && *cached_stamp == stamp
        {
            return Some(cached.clone());
        }
    }
    let Ok(raw) = std::fs::read_to_string(path) else {
        let mut cache = skill_file_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.remove(&key);
        return None;
    };
    let hint = name_hint_for(path);
    let parsed = parse_skill_content(&raw, &hint, path, source);
    {
        let mut cache = skill_file_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.insert(key, (stamp, parsed.clone()));
    }
    Some(parsed)
}

fn push_skill_file(
    path: &Path,
    source: SkillSource,
    seen: &mut Vec<String>,
    out: &mut Vec<(SkillMeta, String)>,
) {
    let Some((meta, body)) = load_skill_file(path, source) else {
        return;
    };
    let name_key = meta.name.trim().to_lowercase();
    if !name_key.is_empty() {
        if seen.iter().any(|existing| existing == &name_key) {
            return;
        }
        seen.push(name_key);
    }
    out.push((meta, body));
}

fn load_directory_group(
    root: &Path,
    filter: SkillFileFilter,
    source: SkillSource,
    seen: &mut Vec<String>,
    out: &mut Vec<(SkillMeta, String)>,
) {
    let mut files: Vec<PathBuf> = Vec::new();
    collect_skill_files(root, 1, SKILL_MAX_DEPTH, filter, &mut files);
    files.sort();
    files.dedup();
    for path in files {
        push_skill_file(&path, source, seen, out);
    }
}

fn load_root_files(
    paths: &[PathBuf],
    source: SkillSource,
    seen: &mut Vec<String>,
    out: &mut Vec<(SkillMeta, String)>,
) {
    for path in paths {
        // Solo archivos regulares: ignora symlinks y carpetas.
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        push_skill_file(path, source, seen, out);
    }
}

/// Carga las skills del proyecto, de plugins habilitados y las globales,
/// deduplicando por nombre sin distinguir mayúsculas. Prioridad:
///
/// 1. `.kitsune/skills/**` (profundidad 4; se ignora `.kitsune/archive`).
/// 2. Skills de plugins declarativos habilitados (`.kitsune/plugins/<dir>/skills/**`
///    o las declaradas en `plugin.json`), en orden alfabético de plugin.
/// 3. `.skills/**` (profundidad 4: `.md` directos y `SKILL.md` en subcarpetas).
/// 4. `.claude/skills/*/SKILL.md` y subcarpetas con `SKILL.md` (profundidad 4).
/// 5. Raíces del proyecto: `SKILL.md`, `.kitsune/SKILL.md`, `.skills/SKILL.md`
///    (`.kitsune/INSTRUCTIONS.md` es una regla, no una skill).
/// 6. Globales: `state_dir/skills/**` (profundidad 4; no se lee `state_dir/.skills`).
pub fn load_skills(workspace: &Path, state_dir: &Path) -> Vec<(SkillMeta, String)> {
    let mut seen: Vec<String> = Vec::new();
    let mut out: Vec<(SkillMeta, String)> = Vec::new();
    let project = SkillSource::Project;

    // 1) .kitsune/skills/**
    load_directory_group(
        &workspace.join(".kitsune").join("skills"),
        SkillFileFilter::AnyMarkdown,
        project,
        &mut seen,
        &mut out,
    );
    // 2) Skills de plugins habilitados
    let disabled_plugins = crate::plugins::disabled_plugins_from_state(state_dir);
    for path in crate::plugins::plugin_skill_files(workspace, &disabled_plugins) {
        push_skill_file(&path, project, &mut seen, &mut out);
    }
    // 3) .skills/**
    load_directory_group(
        &workspace.join(".skills"),
        SkillFileFilter::AnyMarkdown,
        project,
        &mut seen,
        &mut out,
    );
    // 4) .claude/skills/*/SKILL.md (y subcarpetas con SKILL.md)
    load_directory_group(
        &workspace.join(".claude").join("skills"),
        SkillFileFilter::SkillMdInSubdirs,
        project,
        &mut seen,
        &mut out,
    );
    // 5) Raíces: SKILL.md, .kitsune/SKILL.md y .skills/SKILL.md
    let root_files = [
        workspace.join("SKILL.md"),
        workspace.join(".kitsune").join("SKILL.md"),
        workspace.join(".skills").join("SKILL.md"),
    ];
    load_root_files(&root_files, project, &mut seen, &mut out);
    // 6) Globales: state_dir/skills/** (sin state_dir/.skills)
    load_directory_group(
        &state_dir.join("skills"),
        SkillFileFilter::AnyMarkdown,
        SkillSource::Global,
        &mut seen,
        &mut out,
    );
    out
}

/// Construye el catálogo compacto (una línea por skill) que se inyecta en el prompt.
pub fn catalog_prompt(entries: &[(SkillMeta, String)]) -> String {
    let mut lines: Vec<String> = Vec::new();
    for (meta, _) in entries {
        if meta.is_blocking() {
            continue;
        }
        let name = collapse_ws(&meta.name);
        let description = truncate_chars(&collapse_ws(&meta.description), 140);
        let when = truncate_chars(&collapse_ws(&meta.when_to_use), 120);
        let line = if when.is_empty() {
            format!("- `{name}` — {description}")
        } else {
            format!("- `{name}` — {description} (cuándo: {when})")
        };
        lines.push(line);
    }
    lines.join("\n")
}

/// Busca una skill por nombre (sin distinguir mayúsculas) y devuelve metadatos y cuerpo.
pub fn read_skill(workspace: &Path, state_dir: &Path, name: &str) -> Option<(SkillMeta, String)> {
    let target = name.trim();
    if target.is_empty() {
        return None;
    }
    let target_slug = sanitize_slug(target);
    load_skills(workspace, state_dir)
        .into_iter()
        .find(|(meta, _)| {
            let current = meta.name.trim();
            current.eq_ignore_ascii_case(target)
                || target_slug
                    .as_deref()
                    .map(|slug| current.eq_ignore_ascii_case(slug))
                    .unwrap_or(false)
        })
}

fn is_reserved_windows_name(slug: &str) -> bool {
    let lower = slug.to_ascii_lowercase();
    if !lower.is_ascii() {
        return false;
    }
    if matches!(lower.as_str(), "con" | "prn" | "aux" | "nul") {
        return true;
    }
    let bytes = lower.as_bytes();
    if bytes.len() == 4 {
        let prefix = &lower[..3];
        let digit = bytes[3];
        if (prefix == "com" || prefix == "lpt") && digit.is_ascii_digit() && digit != b'0' {
            return true;
        }
    }
    false
}

/// Normaliza un nombre a slug ASCII (`[a-z0-9-_]`). Rechaza vacíos, más de 48
/// caracteres y nombres reservados de Windows (`con`, `prn`, `aux`, `nul`,
/// `com1`..`com9`, `lpt1`..`lpt9`).
pub fn sanitize_slug(text: &str) -> Option<String> {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    let slug = out.trim_matches('-').to_string();
    if slug.is_empty() || slug.chars().count() > 48 {
        return None;
    }
    if is_reserved_windows_name(&slug) {
        return None;
    }
    Some(slug)
}

fn sanitize_value_for_write(text: &str) -> String {
    let collapsed = collapse_ws(text);
    let bytes = collapsed.as_bytes();
    if bytes.len() >= 2 {
        let first = bytes[0];
        let last = bytes[bytes.len() - 1];
        if (first == b'"' && last == b'"') || (first == b'\'' && last == b'\'') {
            return collapsed[1..collapsed.len() - 1].trim().to_string();
        }
    }
    collapsed
}

fn write_atomic(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|e| format!("crear {}: {e}", parent.display()))?;
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let base = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("archivo");
    let tmp = path.with_file_name(format!("{base}.tmp-{}-{nanos}", std::process::id()));
    if std::fs::write(&tmp, content.as_bytes()).is_ok() {
        if std::fs::rename(&tmp, path).is_ok() {
            return Ok(());
        }
        let _ = std::fs::remove_file(&tmp);
    }
    std::fs::write(path, content.as_bytes())
        .map_err(|e| format!("escribir {}: {e}", path.display()))
}

/// Guarda una skill en el ámbito indicado (`"proyecto"` o global) y devuelve la
/// ruta del `SKILL.md` creado. El nombre se normaliza a slug.
pub fn save_skill(
    workspace: &Path,
    state_dir: &Path,
    scope: &str,
    name: &str,
    description: &str,
    when_to_use: &str,
    body: &str,
) -> Result<PathBuf, String> {
    let slug = sanitize_slug(name).ok_or_else(|| {
        format!(
            "Nombre de skill inválido: `{name}`. Usa letras ASCII, números, guiones o guion bajo (máx. 48)."
        )
    })?;
    let body_norm = body.replace("\r\n", "\n").replace('\r', "\n");
    let body_trimmed = body_norm.trim().to_string();
    let body_chars = body_trimmed.chars().count();
    if body_chars > SKILL_MAX_BODY_CHARS {
        return Err(format!(
            "El cuerpo de la skill ocupa {body_chars} caracteres y el máximo es {SKILL_MAX_BODY_CHARS}."
        ));
    }
    if body_trimmed.is_empty() {
        return Err("El cuerpo de la skill no puede estar vacío.".to_string());
    }
    let description = sanitize_value_for_write(description);
    let when = sanitize_value_for_write(when_to_use);

    let mut content = String::new();
    content.push_str("---\n");
    content.push_str(&format!("name: {slug}\n"));
    content.push_str(&format!("description: {description}\n"));
    if !when.is_empty() {
        content.push_str(&format!("when_to_use: {when}\n"));
    }
    content.push_str("---\n");
    content.push_str(&body_trimmed);
    content.push('\n');

    let root = if scope.trim().eq_ignore_ascii_case("proyecto") {
        workspace.join(".kitsune").join("skills")
    } else {
        state_dir.join("skills")
    };
    let dir = root.join(&slug);
    let path = dir.join("SKILL.md");
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("No se pudo crear la carpeta de la skill `{slug}`: {e}"))?;
    write_atomic(&path, &content)?;
    Ok(path)
}

fn is_under_any_root(path: &Path, roots: &[PathBuf]) -> bool {
    roots.iter().any(|root| {
        std::fs::canonicalize(root)
            .map(|canon| path.starts_with(&canon))
            .unwrap_or(false)
    })
}

/// Borra una skill del proyecto o global localizándola por nombre. Solo permite
/// borrar archivos bajo `.kitsune/skills`, `.skills`, `.claude/skills` o
/// `state_dir/skills`.
pub fn delete_skill(workspace: &Path, state_dir: &Path, name: &str) -> Result<(), String> {
    let target = name.trim();
    if target.is_empty() {
        return Err("Indica el nombre de la skill a borrar.".to_string());
    }
    let target_slug = sanitize_slug(target);
    let entries = load_skills(workspace, state_dir);
    let Some((meta, _)) = entries.into_iter().find(|(meta, _)| {
        let current = meta.name.trim();
        current.eq_ignore_ascii_case(target)
            || target_slug
                .as_deref()
                .map(|slug| current.eq_ignore_ascii_case(slug))
                .unwrap_or(false)
    }) else {
        return Err(format!("No se encontró la skill `{target}`."));
    };
    let path = meta.path;
    let roots = [
        workspace.join(".kitsune").join("skills"),
        workspace.join(".skills"),
        workspace.join(".claude").join("skills"),
        state_dir.join("skills"),
    ];
    let canonical_file = std::fs::canonicalize(&path)
        .map_err(|e| format!("No se pudo resolver la ruta de la skill `{target}`: {e}"))?;
    if !is_under_any_root(&canonical_file, &roots) {
        return Err(format!(
            "La skill `{target}` está fuera de los directorios permitidos; no se borró."
        ));
    }
    std::fs::remove_file(&canonical_file)
        .map_err(|e| format!("No se pudo borrar la skill `{target}`: {e}"))?;
    if let Some(parent) = canonical_file.parent() {
        let is_root = roots
            .iter()
            .filter_map(|root| std::fs::canonicalize(root).ok())
            .any(|root| root.as_path() == parent);
        if !is_root {
            let empty = std::fs::read_dir(parent)
                .map(|mut entries| entries.next().is_none())
                .unwrap_or(false);
            if empty {
                let _ = std::fs::remove_dir(parent);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kitsune-v2-skills-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parseo_de_frontmatter_y_cuerpo() {
        let raw = "---\r\nname: \"Revisar: PRs\"\r\ndescription: 'Revisa los cambios del PR'\r\nwhen_to_use: cuando el usuario pida revisar\r\n---\r\n# Pasos\r\n\r\n1. Leer el diff\r\n";
        let (map, body) = split_frontmatter(raw);
        assert_eq!(map.get("name").map(String::as_str), Some("Revisar: PRs"));
        assert_eq!(
            map.get("description").map(String::as_str),
            Some("Revisa los cambios del PR")
        );
        assert_eq!(
            map.get("when_to_use").map(String::as_str),
            Some("cuando el usuario pida revisar")
        );
        assert!(body.starts_with("# Pasos"));
        assert!(body.contains("1. Leer el diff"));

        let path = Path::new("skills/revisar/SKILL.md");
        let (meta, parsed_body) = parse_skill_content(raw, "revisar", path, SkillSource::Project);
        assert_eq!(meta.name, "Revisar: PRs");
        assert_eq!(meta.description, "Revisa los cambios del PR");
        assert_eq!(meta.when_to_use, "cuando el usuario pida revisar");
        assert_eq!(meta.source, SkillSource::Project);
        assert_eq!(meta.path.as_path(), path);
        assert!(meta.problems.is_empty(), "problemas: {:?}", meta.problems);
        assert!(parsed_body.starts_with("# Pasos"));
        assert!(!parsed_body.contains('\r'));
    }

    #[test]
    fn parseo_sin_frontmatter_y_sin_cierre() {
        let path = Path::new("skills/demo/SKILL.md");
        // Sin frontmatter: nombre por defecto = hint y descripción = primera línea del body.
        let raw = "# Guía rápida\n\nHaz cosas útiles.\n";
        let (meta, body) = parse_skill_content(raw, "demo", path, SkillSource::Global);
        assert_eq!(meta.name, "demo");
        assert!(meta.description.starts_with("Guía rápida"));
        assert!(meta.problems.iter().any(|p| p.contains("sin frontmatter")));
        assert_eq!(body, "# Guía rápida\n\nHaz cosas útiles.");

        // Frontmatter sin cerrar.
        let raw = "---\nname: roto\ndescription: no cierra\ncuerpo sin cierre";
        let (meta, _) = parse_skill_content(raw, "hint", path, SkillSource::Project);
        assert!(
            meta.problems
                .iter()
                .any(|p| p.contains("frontmatter sin cerrar"))
        );
        assert!(meta.is_blocking());
        let (map, body) = split_frontmatter(raw);
        assert!(map.is_empty());
        assert!(body.contains("cuerpo sin cierre"));
    }

    #[test]
    fn problemas_detectados() {
        let path = Path::new("skills/x/SKILL.md");
        let raw = "---\nname:\ndescription:\n---\n# Título de respaldo\n";
        let (meta, _) = parse_skill_content(raw, "", path, SkillSource::Project);
        assert!(meta.problems.iter().any(|p| p.contains("name")));
        assert!(meta.problems.iter().any(|p| p.contains("description")));
        assert!(meta.problems.iter().any(|p| p.contains("when_to_use")));
        // El fallback de descripción sale de la primera línea no vacía del body.
        assert_eq!(meta.description, "Título de respaldo");
        assert!(meta.is_blocking());

        let long_desc = "d".repeat(301);
        let raw = format!(
            "---\nname: larga\ndescription: {long_desc}\nwhen_to_use: siempre\n---\nCuerpo\n"
        );
        let (meta, _) = parse_skill_content(&raw, "x", path, SkillSource::Project);
        assert!(meta.problems.iter().any(|p| p.contains("300")));
        assert!(!meta.is_blocking());

        // Body vacío.
        let raw = "---\nname: vacia\ndescription: algo\nwhen_to_use: nada\n---\n   \n";
        let (meta, body) = parse_skill_content(raw, "x", path, SkillSource::Project);
        assert!(body.is_empty());
        assert!(meta.problems.iter().any(|p| p.contains("body vacío")));

        // Archivo mayor de 64 KB.
        let big_body = "a".repeat(SKILL_MAX_BYTES + 10);
        let raw =
            format!("---\nname: grande\ndescription: grande\nwhen_to_use: x\n---\n{big_body}");
        let (meta, _) = parse_skill_content(&raw, "grande", path, SkillSource::Project);
        assert!(meta.problems.iter().any(|p| p.contains("64 KB")));

        // Descripción vacía en frontmatter pero con body: el fallback la rellena.
        let raw =
            "---\nname: demo\ndescription:\nwhen_to_use: cuando sea\n---\nPrimera línea\nSegunda\n";
        let (meta, _) = parse_skill_content(raw, "x", path, SkillSource::Project);
        assert_eq!(meta.description, "Primera línea");
        assert!(meta.problems.iter().any(|p| p.contains("description")));
    }

    #[test]
    fn carga_todas_las_fuentes_con_prioridad_y_exclusiones() {
        let workspace = temp_dir("ws");
        let state = temp_dir("state");
        let write = |path: PathBuf, name: &str, description: &str, body: &str| {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(
                &path,
                format!(
                    "---\nname: {name}\ndescription: {description}\nwhen_to_use: siempre\n---\n{body}\n"
                ),
            )
            .unwrap();
        };

        // 1) .kitsune/skills: máxima prioridad, profundidad 4 y exclusiones.
        let kitsune_skills = workspace.join(".kitsune").join("skills");
        write(
            kitsune_skills.join("revisar").join("SKILL.md"),
            "revisar",
            "Versión .kitsune",
            "Cuerpo .kitsune",
        );
        write(
            kitsune_skills
                .join("a")
                .join("b")
                .join("c")
                .join("profunda.md"),
            "profunda",
            "Skill anidada",
            "Cuerpo profundo",
        );
        write(
            kitsune_skills
                .join("a")
                .join("b")
                .join("c")
                .join("d")
                .join("SKILL.md"),
            "demasiado-profunda",
            "no",
            "No",
        );
        write(
            kitsune_skills
                .join("archive")
                .join("vieja")
                .join("SKILL.md"),
            "vieja",
            "archivada",
            "Vieja",
        );
        write(
            kitsune_skills
                .join("node_modules")
                .join("x")
                .join("SKILL.md"),
            "modulo",
            "no",
            "No",
        );
        write(
            kitsune_skills.join("target").join("x").join("SKILL.md"),
            "target-skill",
            "no",
            "No",
        );
        write(
            kitsune_skills.join(".git").join("x").join("SKILL.md"),
            "git-skill",
            "no",
            "No",
        );

        // 2) .skills: .md directos y SKILL.md en subcarpetas; gana a .claude y a global.
        write(
            workspace.join(".skills").join("SKILL.md"),
            "skills-raiz",
            "Versión .skills",
            "Cuerpo .skills raíz",
        );
        write(
            workspace.join(".skills").join("comun").join("SKILL.md"),
            "comun",
            "Versión .skills",
            "Cuerpo comun .skills",
        );
        write(
            workspace.join(".skills").join("revisar").join("SKILL.md"),
            "revisar",
            "Versión .skills",
            "Cuerpo .skills revisar",
        );
        write(
            workspace.join(".skills").join("suelta.md"),
            "suelta",
            "Suelta en .skills",
            "Cuerpo suelta",
        );
        write(
            workspace
                .join(".skills")
                .join("archive")
                .join("oculta")
                .join("SKILL.md"),
            "oculta-archive",
            "no",
            "No",
        );

        // 3) .claude/skills/*/SKILL.md y subcarpetas con SKILL.md.
        write(
            workspace
                .join(".claude")
                .join("skills")
                .join("claude-skill")
                .join("SKILL.md"),
            "claude-skill",
            "De Claude",
            "Cuerpo claude",
        );
        write(
            workspace
                .join(".claude")
                .join("skills")
                .join("claude-skill")
                .join("sub")
                .join("SKILL.md"),
            "claude-sub",
            "Subcarpeta Claude",
            "Cuerpo claude sub",
        );
        write(
            workspace
                .join(".claude")
                .join("skills")
                .join("comun")
                .join("SKILL.md"),
            "comun",
            "Versión claude",
            "Cuerpo comun claude",
        );
        write(
            workspace
                .join(".claude")
                .join("skills")
                .join("revisar")
                .join("SKILL.md"),
            "revisar",
            "Versión claude",
            "Cuerpo claude revisar",
        );
        // En .claude/skills solo cuentan los SKILL.md dentro de subcarpetas.
        std::fs::create_dir_all(workspace.join(".claude").join("skills")).unwrap();
        std::fs::write(
            workspace.join(".claude").join("skills").join("directo.md"),
            "---\nname: claude-directo\ndescription: no\n---\nNo\n",
        )
        .unwrap();
        std::fs::write(
            workspace
                .join(".claude")
                .join("skills")
                .join("claude-skill")
                .join("notas.md"),
            "---\nname: claude-notas\ndescription: no\n---\nNo\n",
        )
        .unwrap();

        // 4) Raíces: SKILL.md del workspace, .kitsune/SKILL.md y .skills/SKILL.md.
        write(
            workspace.join("SKILL.md"),
            "raiz",
            "Versión raíz del proyecto",
            "Cuerpo raíz",
        );
        write(
            workspace.join(".kitsune").join("SKILL.md"),
            "kitsune-raiz",
            "SKILL.md en .kitsune",
            "Cuerpo kitsune raíz",
        );
        // .kitsune/INSTRUCTIONS.md es una regla, no una skill.
        std::fs::write(
            workspace.join(".kitsune").join("INSTRUCTIONS.md"),
            "---\nname: instrucciones\ndescription: regla\n---\nRegla\n",
        )
        .unwrap();
        // Un .md suelto en la raíz del workspace distinto de SKILL.md tampoco es skill.
        std::fs::write(
            workspace.join("OTRA.md"),
            "---\nname: otra-raiz\ndescription: no\n---\nNo\n",
        )
        .unwrap();

        // 5) Globales: state_dir/skills/**; state_dir/.skills no se lee.
        let global = state.join("skills");
        write(
            global.join("global-skill").join("SKILL.md"),
            "global-skill",
            "Solo global",
            "Cuerpo global",
        );
        write(
            global.join("global-directo.md"),
            "global-directo",
            "Global directo",
            "Cuerpo global directo",
        );
        write(
            global.join("revisar").join("SKILL.md"),
            "revisar",
            "Versión global",
            "Cuerpo global revisar",
        );
        write(
            global.join("raiz").join("SKILL.md"),
            "raiz",
            "Versión global de raiz",
            "Cuerpo global raíz",
        );
        write(
            state.join(".skills").join("oculta").join("SKILL.md"),
            "global-oculta",
            "no",
            "No",
        );

        let entries = load_skills(&workspace, &state);
        let names: Vec<&str> = entries.iter().map(|(meta, _)| meta.name.as_str()).collect();
        for expected in [
            "profunda",
            "revisar",
            "skills-raiz",
            "comun",
            "suelta",
            "claude-skill",
            "claude-sub",
            "raiz",
            "kitsune-raiz",
            "global-directo",
            "global-skill",
        ] {
            assert!(names.contains(&expected), "falta {expected}: {names:?}");
        }
        assert_eq!(names.len(), 11, "nombres: {names:?}");
        for excluded in [
            "vieja",
            "modulo",
            "target-skill",
            "git-skill",
            "oculta-archive",
            "demasiado-profunda",
            "claude-directo",
            "claude-notas",
            "instrucciones",
            "otra-raiz",
            "global-oculta",
        ] {
            assert!(
                !names.contains(&excluded),
                "no debería cargarse {excluded}: {names:?}"
            );
        }

        // Prioridad por nombre (dedupe sin distinguir mayúsculas).
        let (meta, body) = read_skill(&workspace, &state, "REVISAR").unwrap();
        assert_eq!(meta.source, SkillSource::Project);
        assert_eq!(meta.description, "Versión .kitsune");
        assert_eq!(body, "Cuerpo .kitsune");

        let (meta, body) = read_skill(&workspace, &state, "comun").unwrap();
        assert_eq!(meta.description, "Versión .skills");
        assert_eq!(body, "Cuerpo comun .skills");

        let (meta, _) = read_skill(&workspace, &state, "skills-raiz").unwrap();
        assert_eq!(meta.description, "Versión .skills");

        let (meta, body) = read_skill(&workspace, &state, "raiz").unwrap();
        assert_eq!(meta.source, SkillSource::Project);
        assert_eq!(meta.description, "Versión raíz del proyecto");
        assert_eq!(body, "Cuerpo raíz");

        let (meta, _) = read_skill(&workspace, &state, "kitsune-raiz").unwrap();
        assert_eq!(meta.source, SkillSource::Project);

        let (meta, _) = read_skill(&workspace, &state, "claude-skill").unwrap();
        assert_eq!(meta.source, SkillSource::Project);
        assert!(read_skill(&workspace, &state, "claude-sub").is_some());
        assert!(read_skill(&workspace, &state, "suelta").is_some());
        assert!(read_skill(&workspace, &state, "profunda").is_some());

        let (meta, body) = read_skill(&workspace, &state, "global-skill").unwrap();
        assert_eq!(meta.source, SkillSource::Global);
        assert_eq!(body, "Cuerpo global");
        let (meta, _) = read_skill(&workspace, &state, "global-directo").unwrap();
        assert_eq!(meta.source, SkillSource::Global);
        assert!(read_skill(&workspace, &state, "inexistente").is_none());

        let _ = std::fs::remove_dir_all(&workspace);
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn catalogo_compacto_y_filtrado() {
        assert_eq!(catalog_prompt(&[]), String::new());

        let meta = |name: &str, description: &str, when: &str, problems: Vec<String>| SkillMeta {
            name: name.to_string(),
            description: description.to_string(),
            when_to_use: when.to_string(),
            path: PathBuf::from("x"),
            source: SkillSource::Project,
            problems,
        };
        let entries = vec![
            (
                meta("revisar", &"d".repeat(200), &"w".repeat(200), vec![]),
                "body".to_string(),
            ),
            (
                meta(
                    "sin-descripcion",
                    "",
                    "",
                    vec!["falta `description`".into()],
                ),
                String::new(),
            ),
            (
                meta("sin-cuando", "Hace algo", "", vec![]),
                "body".to_string(),
            ),
        ];
        let catalog = catalog_prompt(&entries);
        let lines: Vec<&str> = catalog.lines().collect();
        assert_eq!(lines.len(), 2);
        let expected_desc = "d".repeat(140);
        let expected_when = "w".repeat(120);
        assert_eq!(
            lines[0],
            format!("- `revisar` — {expected_desc} (cuándo: {expected_when})")
        );
        assert_eq!(lines[1], "- `sin-cuando` — Hace algo");
    }

    #[test]
    fn guardar_leer_y_borrar_skill() {
        let workspace = temp_dir("ws");
        let state = temp_dir("state");

        let path = save_skill(
            &workspace,
            &state,
            "proyecto",
            "Revisar PRs",
            "Revisa los pull requests",
            "cuando el usuario pida revisar un PR",
            "## Pasos\n1. Leer el diff\n2. Comentar\n",
        )
        .unwrap();
        assert_eq!(
            path,
            workspace
                .join(".kitsune")
                .join("skills")
                .join("revisar-prs")
                .join("SKILL.md")
        );
        assert!(path.is_file());

        let (meta, body) = read_skill(&workspace, &state, "revisar-prs").unwrap();
        assert_eq!(meta.name, "revisar-prs");
        assert_eq!(meta.description, "Revisa los pull requests");
        assert_eq!(meta.when_to_use, "cuando el usuario pida revisar un PR");
        assert_eq!(meta.source, SkillSource::Project);
        assert!(meta.problems.is_empty(), "problemas: {:?}", meta.problems);
        assert!(body.contains("1. Leer el diff"));
        // También se encuentra usando el nombre original (se normaliza a slug).
        assert!(read_skill(&workspace, &state, "Revisar PRs").is_some());

        // Ámbito global por defecto.
        let global_path = save_skill(
            &workspace,
            &state,
            "global",
            "global-demo",
            "Skill global",
            "",
            "Cuerpo global",
        )
        .unwrap();
        assert_eq!(
            global_path,
            state.join("skills").join("global-demo").join("SKILL.md")
        );
        let (global_meta, _) = read_skill(&workspace, &state, "global-demo").unwrap();
        assert_eq!(global_meta.source, SkillSource::Global);

        // Cuerpo demasiado grande.
        let huge = "x".repeat(SKILL_MAX_BODY_CHARS + 1);
        assert!(save_skill(&workspace, &state, "proyecto", "grande", "d", "w", &huge).is_err());
        // Nombre inválido.
        assert!(save_skill(&workspace, &state, "proyecto", "..", "d", "w", "b").is_err());

        delete_skill(&workspace, &state, "revisar-prs").unwrap();
        assert!(!path.exists());
        assert!(!path.parent().unwrap().exists());
        assert!(read_skill(&workspace, &state, "revisar-prs").is_none());
        assert!(delete_skill(&workspace, &state, "revisar-prs").is_err());

        delete_skill(&workspace, &state, "GLOBAL-DEMO").unwrap();
        assert!(!global_path.exists());
        assert!(!global_path.parent().unwrap().exists());
        // La raíz de skills permanece.
        assert!(state.join("skills").is_dir());

        let _ = std::fs::remove_dir_all(&workspace);
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn sanitize_slug_valida_y_rechaza() {
        assert_eq!(sanitize_slug("Hola Mundo!").as_deref(), Some("hola-mundo"));
        assert_eq!(
            sanitize_slug("  --Mi__Skill--  ").as_deref(),
            Some("mi__skill")
        );
        assert_eq!(sanitize_slug("a/b\\c").as_deref(), Some("a-b-c"));
        assert_eq!(sanitize_slug(".."), None);
        assert_eq!(sanitize_slug("../.."), None);
        assert_eq!(sanitize_slug("   "), None);
        assert_eq!(sanitize_slug("---"), None);
        assert_eq!(sanitize_slug(&"a".repeat(49)), None);
        assert!(sanitize_slug(&"a".repeat(48)).is_some());
        for reserved in ["con", "PRN", "aux", "nul", "com1", "COM9", "lpt1", "lpt9"] {
            assert_eq!(sanitize_slug(reserved), None, "reservado: {reserved}");
        }
        assert!(sanitize_slug("com0").is_some());
        assert!(sanitize_slug("console").is_some());
    }

    #[test]
    fn skills_de_plugins_habilitados_y_prioridad() {
        let workspace = temp_dir("ws-plugin");
        let state = temp_dir("state-plugin");
        let write = |path: PathBuf, name: &str, description: &str, body: &str| {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(
                &path,
                format!(
                    "---\nname: {name}\ndescription: {description}\nwhen_to_use: siempre\n---\n{body}\n"
                ),
            )
            .unwrap();
        };
        let plugin = workspace.join(".kitsune").join("plugins").join("equipo");
        std::fs::create_dir_all(&plugin).unwrap();
        std::fs::write(
            plugin.join("plugin.json"),
            r#"{"name":"equipo","skills":["skills"]}"#,
        )
        .unwrap();
        write(
            plugin.join("skills").join("plugin-skill").join("SKILL.md"),
            "plugin-skill",
            "Versión plugin",
            "Cuerpo plugin",
        );
        write(
            plugin.join("skills").join("compartida").join("SKILL.md"),
            "compartida",
            "Versión plugin",
            "Cuerpo plugin compartida",
        );
        write(
            plugin.join("skills").join("solo-plugin").join("SKILL.md"),
            "solo-plugin",
            "Solo plugin",
            "Cuerpo solo plugin",
        );

        write(
            workspace
                .join(".kitsune")
                .join("skills")
                .join("compartida")
                .join("SKILL.md"),
            "compartida",
            "Versión .kitsune",
            "Cuerpo .kitsune",
        );
        write(
            workspace
                .join(".skills")
                .join("plugin-skill")
                .join("SKILL.md"),
            "plugin-skill",
            "Versión .skills",
            "Cuerpo .skills",
        );
        write(
            workspace
                .join(".claude")
                .join("skills")
                .join("plugin-skill")
                .join("SKILL.md"),
            "plugin-skill",
            "Versión claude",
            "Cuerpo claude",
        );

        let entries = load_skills(&workspace, &state);
        let names: Vec<&str> = entries.iter().map(|(meta, _)| meta.name.as_str()).collect();
        assert!(names.contains(&"plugin-skill"), "nombres: {names:?}");
        assert!(names.contains(&"solo-plugin"), "nombres: {names:?}");
        assert!(names.contains(&"compartida"), "nombres: {names:?}");
        assert_eq!(names.len(), 3, "nombres: {names:?}");

        // .kitsune/skills gana al plugin; el plugin gana a .skills/.claude/global.
        let (meta, body) = read_skill(&workspace, &state, "compartida").unwrap();
        assert_eq!(meta.description, "Versión .kitsune");
        assert_eq!(body, "Cuerpo .kitsune");
        let (meta, body) = read_skill(&workspace, &state, "plugin-skill").unwrap();
        assert_eq!(meta.source, SkillSource::Project);
        assert_eq!(meta.description, "Versión plugin");
        assert_eq!(body, "Cuerpo plugin");
        let canon_ws = std::fs::canonicalize(&workspace).unwrap();
        assert!(meta.path.starts_with(&canon_ws), "ruta: {:?}", meta.path);

        // Con el plugin deshabilitado en preferencias, sus skills desaparecen y
        // se usa la siguiente fuente en prioridad.
        std::fs::write(
            state.join("preferences.json"),
            r#"{"disabled_plugins":["equipo"]}"#,
        )
        .unwrap();
        let entries = load_skills(&workspace, &state);
        let names: Vec<&str> = entries.iter().map(|(meta, _)| meta.name.as_str()).collect();
        assert!(!names.contains(&"solo-plugin"), "nombres: {names:?}");
        assert!(names.contains(&"plugin-skill"), "nombres: {names:?}");
        let (meta, _) = read_skill(&workspace, &state, "plugin-skill").unwrap();
        assert_eq!(meta.description, "Versión .skills");

        let _ = std::fs::remove_dir_all(&workspace);
        let _ = std::fs::remove_dir_all(&state);
    }
}
