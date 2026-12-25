//! Memoria persistente en Markdown (estilo Gentle), sin SQLite.
//!
//! Cada recuerdo es un archivo `.md` con frontmatter mínimo (`id`, `scope`,
//! `source`, `updated`). La memoria de proyecto vive en
//! `workspace/.kitsune/memory/` y la global/usuario en `state_dir/memory/`.
//! Las rutas permitidas para actualizar u olvidar se registran al listar o
//! añadir recuerdos (y la memoria de proyecto se reconoce además por estructura).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemoryItem {
    pub id: String,
    pub scope: String,
    pub text: String,
    pub source: String,
    pub updated_at: u64,
    pub path: PathBuf,
    pub project: bool,
}

pub const MEMORY_MAX_ITEMS: usize = 250;
pub const MEMORY_PROMPT_BUDGET_CHARS: usize = 1400;
/// Límite de caracteres del texto de un recuerdo.
pub const MEMORY_MAX_TEXT_CHARS: usize = 1000;
/// Número máximo de recuerdos incluidos en el prompt.
pub const MEMORY_PROMPT_MAX_ITEMS: usize = 40;
const MEMORY_PROMPT_HEADER: &str =
    "# Memoria persistente (respétala salvo que el usuario indique lo contrario)";

fn allowed_roots() -> &'static Mutex<Vec<PathBuf>> {
    static ROOTS: OnceLock<Mutex<Vec<PathBuf>>> = OnceLock::new();
    ROOTS.get_or_init(|| Mutex::new(Vec::new()))
}

fn register_root(root: &Path) {
    let Ok(canon) = std::fs::canonicalize(root) else {
        return;
    };
    let mut list = allowed_roots()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if !list.iter().any(|existing| existing == &canon) {
        list.push(canon);
    }
}

fn project_memory_dir(workspace: &Path) -> PathBuf {
    workspace.join(".kitsune").join("memory")
}

fn global_memory_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("memory")
}

fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn file_mtime_epoch(path: &Path) -> u64 {
    std::fs::metadata(path)
        .ok()
        .and_then(|meta| meta.modified().ok())
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn default_scope_for(project: bool) -> &'static str {
    if project { "proyecto" } else { "global" }
}

fn normalize_scope(scope: &str) -> Option<&'static str> {
    match scope.trim().to_ascii_lowercase().as_str() {
        "proyecto" | "project" => Some("proyecto"),
        "global" => Some("global"),
        "usuario" | "user" => Some("usuario"),
        _ => None,
    }
}

/// Minúsculas, sin espacios sobrantes y con el espacio en blanco colapsado.
pub fn normalize_text(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn split_memory_doc(raw: &str) -> (BTreeMap<String, String>, String) {
    let normalized = raw
        .strip_prefix('\u{feff}')
        .unwrap_or(raw)
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let mut lines = normalized.lines();
    let first = lines.next().unwrap_or("");
    if first.trim() != "---" {
        return (BTreeMap::new(), normalized.trim().to_string());
    }
    let mut map = BTreeMap::new();
    let mut body_lines: Vec<&str> = Vec::new();
    let mut closed = false;
    for line in lines {
        if !closed {
            if line.trim() == "---" {
                closed = true;
                continue;
            }
            if let Some((key, value)) = line.split_once(':') {
                let key = key.trim().to_ascii_lowercase();
                let value = value
                    .trim()
                    .trim_matches('"')
                    .trim_matches('\'')
                    .trim()
                    .to_string();
                if !key.is_empty() {
                    map.insert(key, value);
                }
            }
        } else {
            body_lines.push(line);
        }
    }
    if !closed {
        // Sin cierre de frontmatter: se tolera como texto plano.
        return (BTreeMap::new(), normalized.trim().to_string());
    }
    (map, body_lines.join("\n").trim().to_string())
}

fn render_memory(id: &str, scope: &str, source: &str, updated_at: u64, text: &str) -> String {
    format!(
        "---\nid: {id}\nscope: {scope}\nsource: {source}\nupdated: {updated_at}\n---\n{}\n",
        text.trim()
    )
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

type MemoryCacheKey = (PathBuf, bool);
type MemoryCacheValue = (FileStamp, Option<MemoryItem>);
type MemoryCache = HashMap<MemoryCacheKey, MemoryCacheValue>;

fn memory_file_cache() -> &'static Mutex<MemoryCache> {
    static CACHE: OnceLock<Mutex<MemoryCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn parse_memory_content(path: &Path, raw: &str, project: bool) -> Option<MemoryItem> {
    let (map, body) = split_memory_doc(raw);
    let text = body.trim().to_string();
    if text.is_empty() {
        return None;
    }
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    let id = map
        .get("id")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(|value| value.to_string())
        .unwrap_or_else(|| stem.to_string());
    if id.trim().is_empty() {
        return None;
    }
    let scope = map
        .get("scope")
        .and_then(|value| normalize_scope(value))
        .unwrap_or_else(|| default_scope_for(project))
        .to_string();
    let source = map
        .get("source")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(|value| value.to_string())
        .unwrap_or_else(|| "manual".to_string());
    let updated_at = map
        .get("updated")
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or_else(|| file_mtime_epoch(path));
    Some(MemoryItem {
        id,
        scope,
        text,
        source,
        updated_at,
        path: path.to_path_buf(),
        project,
    })
}

fn parse_memory_file(path: &Path, project: bool) -> Option<MemoryItem> {
    let key = (path.to_path_buf(), project);
    let Some(stamp) = file_stamp(path) else {
        let mut cache = memory_file_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.remove(&key);
        return None;
    };
    {
        let cache = memory_file_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some((cached_stamp, cached)) = cache.get(&key)
            && *cached_stamp == stamp
        {
            return cached.clone();
        }
    }
    let Ok(raw) = std::fs::read_to_string(path) else {
        let mut cache = memory_file_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.remove(&key);
        return None;
    };
    let item = parse_memory_content(path, &raw, project);
    {
        let mut cache = memory_file_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.insert(key, (stamp, item.clone()));
    }
    item
}

fn is_markdown_file(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.eq_ignore_ascii_case("md"))
        .unwrap_or(false)
}

fn collect_memory_dir(dir: &Path, project: bool, out: &mut Vec<MemoryItem>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            if !is_markdown_file(path) {
                return false;
            }
            std::fs::symlink_metadata(path)
                .map(|meta| meta.file_type().is_file())
                .unwrap_or(false)
        })
        .collect();
    paths.sort();
    for path in paths {
        if let Some(item) = parse_memory_file(&path, project) {
            out.push(item);
        }
    }
}

/// Lista la memoria de proyecto y la global/usuario, ordenada por `updated_at`
/// descendente. Tolerante a archivos sin frontmatter (el cuerpo completo es el
/// texto y el ámbito se deduce de la carpeta).
pub fn list_memory(workspace: &Path, state_dir: &Path) -> Vec<MemoryItem> {
    let project_root = project_memory_dir(workspace);
    let global_root = global_memory_dir(state_dir);
    register_root(&project_root);
    register_root(&global_root);
    let mut items: Vec<MemoryItem> = Vec::new();
    collect_memory_dir(&project_root, true, &mut items);
    collect_memory_dir(&global_root, false, &mut items);
    items.sort_by(|a, b| {
        b.updated_at
            .cmp(&a.updated_at)
            .then_with(|| b.project.cmp(&a.project))
            .then_with(|| a.id.to_lowercase().cmp(&b.id.to_lowercase()))
            .then_with(|| a.path.cmp(&b.path))
    });
    items
}

fn slug_from_text(text: &str, max_words: usize, max_chars: usize) -> String {
    let mut pieces: Vec<String> = Vec::new();
    for word in text.split_whitespace() {
        let raw: String = word
            .chars()
            .filter_map(|ch| {
                if ch.is_ascii_alphanumeric() {
                    Some(ch.to_ascii_lowercase())
                } else if ch == '-' || ch == '_' {
                    Some(ch)
                } else {
                    None
                }
            })
            .collect();
        let piece = raw.trim_matches('-').to_string();
        if piece.is_empty() {
            continue;
        }
        pieces.push(piece);
        if pieces.len() >= max_words {
            break;
        }
    }
    let joined = pieces.join("-");
    let limited: String = joined.chars().take(max_chars).collect();
    limited.trim_matches('-').to_string()
}

fn existing_memory_stems(project_root: &Path, global_root: &Path) -> Vec<String> {
    let mut stems: Vec<String> = Vec::new();
    for dir in [project_root, global_root] {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !is_markdown_file(&path) {
                continue;
            }
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                stems.push(stem.to_ascii_lowercase());
            }
        }
    }
    stems
}

fn unique_memory_id(base: &str, existing: &[String]) -> String {
    if !existing.iter().any(|id| id.as_str() == base) {
        return base.to_string();
    }
    for suffix in 2..=9999u32 {
        let candidate = format!("{base}-{suffix}");
        if !existing.iter().any(|id| id.as_str() == candidate.as_str()) {
            return candidate;
        }
    }
    format!("{base}-{}", now_epoch_secs())
}

/// Añade un recuerdo (o refresca uno equivalente dentro del mismo ámbito).
///
/// `scope` válido: `"proyecto"` (por defecto si es desconocido), `"global"` o
/// `"usuario"`. Si ya existe un recuerdo con el mismo texto normalizado en el
/// mismo ámbito, actualiza `source`/`updated_at` y devuelve el existente.
pub fn add_memory(
    workspace: &Path,
    state_dir: &Path,
    scope: &str,
    text: &str,
    source: &str,
) -> Result<MemoryItem, String> {
    let cleaned = text.trim();
    if cleaned.is_empty() {
        return Err("El recuerdo está vacío.".to_string());
    }
    let char_count = cleaned.chars().count();
    if char_count > MEMORY_MAX_TEXT_CHARS {
        return Err(format!(
            "El recuerdo ocupa {char_count} caracteres y el máximo es {MEMORY_MAX_TEXT_CHARS}."
        ));
    }
    let scope = normalize_scope(scope).unwrap_or("proyecto");
    let source = {
        let collapsed = source.split_whitespace().collect::<Vec<_>>().join(" ");
        if collapsed.is_empty() {
            "manual".to_string()
        } else {
            collapsed
        }
    };
    let project = scope == "proyecto";
    let project_root = project_memory_dir(workspace);
    let global_root = global_memory_dir(state_dir);
    let root = if project {
        project_root.clone()
    } else {
        global_root.clone()
    };
    std::fs::create_dir_all(&root).map_err(|e| {
        format!(
            "No se pudo crear la carpeta de memoria {}: {e}",
            root.display()
        )
    })?;
    register_root(&project_root);
    register_root(&global_root);
    register_root(&root);

    let existing = list_memory(workspace, state_dir);
    let normalized_new = normalize_text(cleaned);
    if let Some(found) = existing
        .iter()
        .find(|item| item.project == project && normalize_text(&item.text) == normalized_new)
    {
        // Dedupe dentro del mismo ámbito: refresca metadatos y devuelve el existente.
        let now = now_epoch_secs();
        let content = render_memory(&found.id, &found.scope, &source, now, &found.text);
        write_atomic(&found.path, &content)?;
        return Ok(MemoryItem {
            source,
            updated_at: now,
            path: found.path.clone(),
            ..found.clone()
        });
    }
    if existing.len() >= MEMORY_MAX_ITEMS {
        return Err(format!(
            "Se alcanzó el límite de {MEMORY_MAX_ITEMS} recuerdos; olvida alguno antes de añadir más."
        ));
    }
    let base = {
        let slug = slug_from_text(cleaned, 6, 40);
        if slug.is_empty() {
            "memoria".to_string()
        } else {
            slug
        }
    };
    let stems = existing_memory_stems(&project_root, &global_root);
    let id = unique_memory_id(&base, &stems);
    let path = root.join(format!("{id}.md"));
    let now = now_epoch_secs();
    let content = render_memory(&id, scope, &source, now, cleaned);
    write_atomic(&path, &content)?;
    Ok(MemoryItem {
        id,
        scope: scope.to_string(),
        text: cleaned.to_string(),
        source,
        updated_at: now,
        path,
        project,
    })
}

fn canonical_parent_of(path: &Path) -> Option<PathBuf> {
    let parent = path.parent()?;
    if parent.as_os_str().is_empty() {
        return std::fs::canonicalize(std::env::current_dir().ok()?).ok();
    }
    std::fs::canonicalize(parent).ok()
}

fn is_memory_dir(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(|name| name.eq_ignore_ascii_case("memory"))
        .unwrap_or(false)
}

/// Reconoce por estructura una carpeta de memoria no registrada todavía:
/// `.../.kitsune/memory` (proyecto) o `<state_dir>/memory` (global/usuario).
/// Se rechaza cualquier `memory` que parezca colgar de un workspace de proyecto
/// (p. ej. `workspace/memory`), que debe vivir en `workspace/.kitsune/memory`.
fn is_allowed_memory_dir(parent: &Path) -> bool {
    if !is_memory_dir(parent) {
        return false;
    }
    let Some(container) = parent.parent() else {
        return false;
    };
    if container
        .file_name()
        .and_then(|name| name.to_str())
        .map(|name| name.eq_ignore_ascii_case(".kitsune"))
        .unwrap_or(false)
    {
        return true;
    }
    if container.join(".kitsune").exists() || container.join(".git").exists() {
        return false;
    }
    for ancestor in container.ancestors() {
        if ancestor
            .file_name()
            .and_then(|name| name.to_str())
            .map(|name| name.eq_ignore_ascii_case(".kitsune"))
            .unwrap_or(false)
        {
            return false;
        }
    }
    true
}

/// Comprueba que `path` sea un `.md` dentro de una raíz de memoria permitida.
///
/// La ruta se valida canonicalizando la carpeta padre (para neutralizar `..` y
/// enlaces): se admite si cuelga de una raíz registrada por `list_memory` /
/// `add_memory` o si su carpeta canónica es directamente una carpeta `memory`
/// (memoria de proyecto en `workspace/.kitsune/memory` o memoria global en
/// `state_dir/memory`). Devuelve la ruta canonizada (padre + nombre de archivo).
fn allowed_memory_candidate(path: &Path) -> Option<PathBuf> {
    let file_name = path.file_name()?;
    let name = file_name.to_str()?;
    if name == "." || name == ".." || !name.to_ascii_lowercase().ends_with(".md") {
        return None;
    }
    let parent = canonical_parent_of(path)?;
    let candidate = parent.join(file_name);
    // Rechaza enlaces simbólicos para no escribir/borrar fuera de la raíz.
    if let Ok(meta) = std::fs::symlink_metadata(&candidate)
        && meta.file_type().is_symlink()
    {
        return None;
    }
    let registered = {
        let list = allowed_roots()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        list.iter().any(|root| candidate.starts_with(root))
    };
    let allowed = registered || is_allowed_memory_dir(&parent);
    if allowed { Some(candidate) } else { None }
}

/// Actualiza el texto de un recuerdo existente conservando su frontmatter
/// (`id`, `scope`, `source`) y fijando `updated` a la hora actual.
#[cfg(test)]
pub fn update_memory_file(path: &Path, text: &str) -> Result<(), String> {
    let cleaned = text.trim();
    if cleaned.is_empty() {
        return Err("El recuerdo está vacío.".to_string());
    }
    let char_count = cleaned.chars().count();
    if char_count > MEMORY_MAX_TEXT_CHARS {
        return Err(format!(
            "El recuerdo ocupa {char_count} caracteres y el máximo es {MEMORY_MAX_TEXT_CHARS}."
        ));
    }
    let Some(candidate) = allowed_memory_candidate(path) else {
        return Err(format!(
            "Ruta de memoria no permitida: {}. Solo se admite memoria dentro de .kitsune/memory o del directorio de memoria del usuario.",
            path.display()
        ));
    };
    let raw = std::fs::read_to_string(&candidate)
        .map_err(|e| format!("No se pudo leer el recuerdo {}: {e}", candidate.display()))?;
    let (map, _) = split_memory_doc(&raw);
    let parent = candidate.parent().unwrap_or_else(|| Path::new(""));
    let is_project = parent
        .file_name()
        .and_then(|name| name.to_str())
        .map(|name| name.eq_ignore_ascii_case("memory"))
        .unwrap_or(false)
        && parent
            .parent()
            .and_then(|grand| grand.file_name())
            .and_then(|name| name.to_str())
            .map(|name| name.eq_ignore_ascii_case(".kitsune"))
            .unwrap_or(false);
    let stem = candidate
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("recuerdo");
    let id = map
        .get("id")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(|value| value.to_string())
        .unwrap_or_else(|| stem.to_string());
    let scope = map
        .get("scope")
        .and_then(|value| normalize_scope(value))
        .unwrap_or_else(|| default_scope_for(is_project))
        .to_string();
    let source = map
        .get("source")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(|value| value.to_string())
        .unwrap_or_else(|| "manual".to_string());
    let now = now_epoch_secs();
    let content = render_memory(&id, &scope, &source, now, cleaned);
    write_atomic(&candidate, &content)
}

/// Borra el archivo de un recuerdo tras verificar que su carpeta canónica está
/// bajo una raíz de memoria permitida.
pub fn forget_memory(path: &Path) -> Result<(), String> {
    let Some(candidate) = allowed_memory_candidate(path) else {
        return Err(format!(
            "Ruta de memoria no permitida: {}. Solo se puede olvidar memoria dentro de .kitsune/memory o del directorio de memoria del usuario.",
            path.display()
        ));
    };
    if !candidate.is_file() {
        return Err(format!("El recuerdo no existe: {}", candidate.display()));
    }
    std::fs::remove_file(&candidate)
        .map_err(|e| format!("No se pudo borrar el recuerdo {}: {e}", candidate.display()))
}

/// Busca un recuerdo por `id` (sin distinguir mayúsculas) y lo borra.
/// Devuelve `Ok(true)` si encontró y borró alguno.
pub fn forget_by_id(workspace: &Path, state_dir: &Path, id: &str) -> Result<bool, String> {
    let target = id.trim();
    if target.is_empty() {
        return Ok(false);
    }
    let items = list_memory(workspace, state_dir);
    let matches: Vec<MemoryItem> = items
        .into_iter()
        .filter(|item| item.id.eq_ignore_ascii_case(target))
        .collect();
    if matches.is_empty() {
        return Ok(false);
    }
    let mut removed = false;
    for item in matches {
        match forget_memory(&item.path) {
            Ok(()) => removed = true,
            Err(err) => {
                if item.path.exists() {
                    return Err(err);
                }
                removed = true;
            }
        }
    }
    Ok(removed)
}

/// Filtra los recuerdos que contienen todos los términos de `query` (sin
/// distinguir mayúsculas) en `id`, `scope` o `text`.
pub fn search_memory(items: &[MemoryItem], query: &str) -> Vec<MemoryItem> {
    let terms: Vec<String> = query
        .split_whitespace()
        .map(|term| term.to_lowercase())
        .collect();
    if terms.is_empty() {
        return items.to_vec();
    }
    items
        .iter()
        .filter(|item| {
            let haystack = format!("{} {} {}", item.id, item.scope, item.text).to_lowercase();
            terms.iter().all(|term| haystack.contains(term.as_str()))
        })
        .cloned()
        .collect()
}

fn tokenize(text: &str) -> HashSet<String> {
    text.split(|ch: char| !ch.is_alphanumeric())
        .filter(|token| token.chars().count() >= 2)
        .map(|token| token.to_lowercase())
        .collect()
}

/// Construye el bloque de memoria para el prompt: prioriza recuerdos con
/// solape de tokens con `objective` y los más recientes, respetando `max_chars`
/// y como máximo [`MEMORY_PROMPT_MAX_ITEMS`] elementos.
pub fn memory_prompt(items: &[MemoryItem], objective: &str, max_chars: usize) -> String {
    if items.is_empty() {
        return String::new();
    }
    let header_chars = MEMORY_PROMPT_HEADER.chars().count();
    if max_chars <= header_chars {
        return String::new();
    }
    let objective_tokens = tokenize(objective);
    let now = now_epoch_secs();
    let mut scored: Vec<(f64, usize)> = items
        .iter()
        .enumerate()
        .map(|(index, item)| {
            let item_tokens = tokenize(&format!("{} {} {}", item.id, item.scope, item.text));
            let overlap = objective_tokens.intersection(&item_tokens).count() as f64;
            let age_secs = now.saturating_sub(item.updated_at);
            let recency = if item.updated_at == 0 {
                0.0
            } else if age_secs < 3_600 {
                2.0
            } else if age_secs < 86_400 {
                1.5
            } else if age_secs < 7 * 86_400 {
                1.0
            } else if age_secs < 30 * 86_400 {
                0.5
            } else {
                0.0
            };
            let project_bonus = if item.project { 0.25 } else { 0.0 };
            (overlap * 2.0 + recency + project_bonus, index)
        })
        .collect();
    scored.sort_by(|a, b| {
        let ia = a.1;
        let ib = b.1;
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| items[ib].updated_at.cmp(&items[ia].updated_at))
            .then_with(|| items[ia].id.cmp(&items[ib].id))
            .then_with(|| ia.cmp(&ib))
    });

    let mut out = String::from(MEMORY_PROMPT_HEADER);
    let mut used_chars = header_chars;
    let mut included = 0usize;
    for (_, index) in scored {
        if included >= MEMORY_PROMPT_MAX_ITEMS {
            break;
        }
        let Some(item) = items.get(index) else {
            continue;
        };
        let text = item.text.split_whitespace().collect::<Vec<_>>().join(" ");
        let scope = item.scope.trim();
        let line = format!("- [{scope}] {text}");
        let line_chars = line.chars().count();
        let separator = 1usize;
        if used_chars + separator + line_chars <= max_chars {
            out.push('\n');
            out.push_str(&line);
            used_chars += separator + line_chars;
            included += 1;
            continue;
        }
        // No cabe completo: se intenta truncar solo si queda espacio razonable.
        let remaining = max_chars.saturating_sub(used_chars + separator);
        if remaining >= 24 {
            let prefix = format!("- [{scope}] ");
            let prefix_chars = prefix.chars().count();
            let available = remaining.saturating_sub(1); // reserva para '…'
            if available > prefix_chars + 4 {
                let text_budget = available - prefix_chars;
                let truncated: String = text.chars().take(text_budget.saturating_sub(1)).collect();
                let truncated = truncated.trim_end();
                out.push('\n');
                out.push_str(&prefix);
                out.push_str(truncated);
                out.push('…');
                included += 1;
            }
        }
        break;
    }
    if included == 0 {
        return String::new();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kitsune-v2-memory-{tag}-{}-{}",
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
    fn normalize_text_colapsa_y_minusculas() {
        assert_eq!(
            normalize_text("  Hola   MUNDO\tdel  repo \n"),
            "hola mundo del repo"
        );
    }

    #[test]
    fn add_dedupe_list_y_search() {
        let workspace = temp_dir("ws");
        let state = temp_dir("state");

        // Ámbito desconocido => proyecto por defecto.
        let first = add_memory(
            &workspace,
            &state,
            "desconocido",
            "  Prefiero respuestas breves en español.  ",
            "manual",
        )
        .unwrap();
        assert_eq!(first.scope, "proyecto");
        assert!(first.project);
        assert_eq!(first.source, "manual");
        assert_eq!(first.text, "Prefiero respuestas breves en español.");
        assert!(
            first
                .path
                .starts_with(workspace.join(".kitsune").join("memory"))
        );
        assert!(first.path.is_file());
        assert!(first.updated_at > 0);
        assert_eq!(first.id, "prefiero-respuestas-breves-en-espaol");

        let second = add_memory(
            &workspace,
            &state,
            "usuario",
            "Siempre usar tabs en este repo.",
            "agente",
        )
        .unwrap();
        assert_eq!(second.scope, "usuario");
        assert!(!second.project);
        assert!(second.path.starts_with(state.join("memory")));
        assert_eq!(second.id, "siempre-usar-tabs-en-este-repo");

        // Dedupe por texto normalizado dentro del mismo ámbito.
        let again = add_memory(
            &workspace,
            &state,
            "proyecto",
            "  PREFIERO   respuestas breves en español. ",
            "propuesta",
        )
        .unwrap();
        assert_eq!(again.id, first.id);
        assert_eq!(again.text, first.text);
        assert_eq!(again.source, "propuesta");
        assert_eq!(again.path, first.path);

        let items = list_memory(&workspace, &state);
        assert_eq!(items.len(), 2);
        assert!(
            items
                .iter()
                .any(|item| item.id == first.id && item.source == "propuesta")
        );
        assert!(items.iter().any(|item| item.id == second.id));
        // Orden por updated_at descendente.
        for pair in items.windows(2) {
            assert!(pair[0].updated_at >= pair[1].updated_at);
        }

        // Búsqueda: todos los términos deben aparecer.
        let found = search_memory(&items, "TABS repo");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, second.id);
        assert!(search_memory(&items, "inexistente").is_empty());
        assert_eq!(search_memory(&items, "   ").len(), 2);

        // Colisión de id: mismo prefijo de 6 palabras, texto distinto.
        let third = add_memory(
            &workspace,
            &state,
            "proyecto",
            "Siempre usar tabs en este repo pero con ancho 4.",
            "manual",
        )
        .unwrap();
        assert_eq!(third.id, format!("{}-2", second.id));

        // Sin frontmatter y con ámbito por carpeta.
        let plain = workspace
            .join(".kitsune")
            .join("memory")
            .join("nota-suelta.md");
        std::fs::write(&plain, "Nota sin frontmatter sobre despliegues").unwrap();
        let with_plain = list_memory(&workspace, &state);
        let nota = with_plain
            .iter()
            .find(|item| item.id == "nota-suelta")
            .unwrap();
        assert_eq!(nota.scope, "proyecto");
        assert!(nota.project);
        assert_eq!(nota.text, "Nota sin frontmatter sobre despliegues");
        assert_eq!(nota.source, "manual");

        // Archivos no .md ignorados.
        std::fs::write(
            workspace
                .join(".kitsune")
                .join("memory")
                .join("ignorado.txt"),
            "no es memoria",
        )
        .unwrap();
        assert!(
            list_memory(&workspace, &state)
                .iter()
                .all(|item| item.id != "ignorado")
        );

        let _ = std::fs::remove_dir_all(&workspace);
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn limite_y_validaciones_de_texto() {
        let workspace = temp_dir("ws");
        let state = temp_dir("state");
        assert!(add_memory(&workspace, &state, "proyecto", "   ", "manual").is_err());
        let huge = "a".repeat(MEMORY_MAX_TEXT_CHARS + 1);
        assert!(add_memory(&workspace, &state, "proyecto", &huge, "manual").is_err());
        let ok = add_memory(
            &workspace,
            &state,
            "proyecto",
            &"a".repeat(MEMORY_MAX_TEXT_CHARS),
            "manual",
        )
        .unwrap();
        assert_eq!(ok.text.chars().count(), MEMORY_MAX_TEXT_CHARS);
        let _ = std::fs::remove_dir_all(&workspace);
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn prompt_respeta_presupuesto_y_prioriza_objetivo() {
        assert_eq!(
            memory_prompt(&[], "objetivo", MEMORY_PROMPT_BUDGET_CHARS),
            ""
        );
        let workspace = temp_dir("ws");
        let state = temp_dir("state");
        let now = now_epoch_secs();
        let items = vec![
            MemoryItem {
                id: "alpha".into(),
                scope: "proyecto".into(),
                text: "Usar tabs para indentar en Rust".into(),
                source: "manual".into(),
                updated_at: now.saturating_sub(90_000),
                path: PathBuf::from("a.md"),
                project: true,
            },
            MemoryItem {
                id: "beta".into(),
                scope: "global".into(),
                text: "El usuario prefiere respuestas concisas".into(),
                source: "manual".into(),
                updated_at: now,
                path: PathBuf::from("b.md"),
                project: false,
            },
        ];
        let prompt = memory_prompt(
            &items,
            "indentar con tabs en Rust",
            MEMORY_PROMPT_BUDGET_CHARS,
        );
        assert!(prompt.starts_with(MEMORY_PROMPT_HEADER));
        // El recuerdo con solape de tokens va primero aunque sea menos reciente.
        let pos_alpha = prompt.find("Usar tabs para indentar en Rust").unwrap();
        let pos_beta = prompt
            .find("El usuario prefiere respuestas concisas")
            .unwrap();
        assert!(pos_alpha < pos_beta);
        assert!(prompt.contains("- [proyecto] Usar tabs para indentar en Rust"));
        assert!(prompt.contains("- [global] El usuario prefiere respuestas concisas"));
        assert!(prompt.chars().count() <= MEMORY_PROMPT_BUDGET_CHARS);

        // Presupuesto pequeño: respeta max_chars y trunca si hace falta.
        let tiny_budget = MEMORY_PROMPT_HEADER.chars().count() + 70;
        let tiny = memory_prompt(&items, "tabs", tiny_budget);
        assert!(tiny.chars().count() <= tiny_budget);
        assert!(tiny.starts_with(MEMORY_PROMPT_HEADER));
        assert!(tiny_lines_ok(&tiny));

        // Presupuesto insuficiente para el encabezado => vacío.
        assert_eq!(memory_prompt(&items, "tabs", 10), "");

        // Máximo de 40 elementos.
        let many: Vec<MemoryItem> = (0..60)
            .map(|index| MemoryItem {
                id: format!("m{index}"),
                scope: "proyecto".into(),
                text: format!("recuerdo numero {index}"),
                source: "manual".into(),
                updated_at: now.saturating_sub(index as u64),
                path: PathBuf::from(format!("m{index}.md")),
                project: true,
            })
            .collect();
        let many_prompt = memory_prompt(&many, "recuerdo", 100_000);
        let lines: Vec<&str> = many_prompt.lines().collect();
        assert_eq!(lines.len(), 1 + MEMORY_PROMPT_MAX_ITEMS);

        let _ = std::fs::remove_dir_all(&workspace);
        let _ = std::fs::remove_dir_all(&state);
    }

    fn tiny_lines_ok(prompt: &str) -> bool {
        prompt
            .lines()
            .skip(1)
            .all(|line| line.starts_with("- [") && !line.is_empty())
    }

    #[test]
    fn actualizar_y_olvidar_con_proteccion_de_rutas() {
        let workspace = temp_dir("ws");
        let state = temp_dir("state");

        let project_item = add_memory(
            &workspace,
            &state,
            "proyecto",
            "Usar siempre cargo fmt antes de commitear",
            "manual",
        )
        .unwrap();
        let global_item = add_memory(
            &workspace,
            &state,
            "global",
            "Responder en español salvo que se pida otra cosa",
            "agente",
        )
        .unwrap();

        // Actualización conservando frontmatter.
        let new_text = "Usar cargo fmt y cargo clippy antes de commitear";
        update_memory_file(&project_item.path, new_text).unwrap();
        let items = list_memory(&workspace, &state);
        let updated = items
            .iter()
            .find(|item| item.id == project_item.id)
            .unwrap();
        assert_eq!(updated.text, new_text);
        assert_eq!(updated.scope, "proyecto");
        assert_eq!(updated.source, "manual");
        assert_eq!(updated.id, project_item.id);
        let raw = std::fs::read_to_string(&project_item.path).unwrap();
        assert!(raw.contains("id: "));
        assert!(raw.contains("scope: proyecto"));
        assert!(raw.contains("source: manual"));
        assert!(raw.contains("updated: "));
        update_memory_file(&global_item.path, "Responder siempre en español").unwrap();
        assert!(update_memory_file(&project_item.path, "   ").is_err());
        assert!(update_memory_file(&project_item.path, &"x".repeat(1001)).is_err());

        // Archivo directo en un directorio de memoria aún no registrado
        // (p. ej. un state_dir nuevo): se reconoce por estructura.
        let otro_state = temp_dir("otro-state");
        let directo_dir = otro_state.join("memory");
        std::fs::create_dir_all(&directo_dir).unwrap();
        let directo = directo_dir.join("directo.md");
        std::fs::write(
            &directo,
            "---\nid: directo\nscope: global\nsource: manual\nupdated: 1\n---\nTexto inicial\n",
        )
        .unwrap();
        update_memory_file(&directo, "Texto actualizado").unwrap();
        let directo_raw = std::fs::read_to_string(&directo).unwrap();
        assert!(directo_raw.contains("Texto actualizado"));
        assert!(directo_raw.contains("id: directo"));
        assert!(directo_raw.contains("scope: global"));
        assert!(directo_raw.contains("source: manual"));
        forget_memory(&directo).unwrap();
        assert!(!directo.exists());
        // `workspace/memory` (sin `.kitsune`) no es una raíz válida.
        let mal_ubicada = workspace.join("memory");
        std::fs::create_dir_all(&mal_ubicada).unwrap();
        let fuera_file = mal_ubicada.join("x.md");
        std::fs::write(&fuera_file, "no").unwrap();
        assert!(forget_memory(&fuera_file).is_err());
        assert!(fuera_file.exists());

        // Traversal y rutas fuera de las raíces permitidas.
        let evil = workspace.join("secreto.md");
        std::fs::write(&evil, "no tocar").unwrap();
        assert!(forget_memory(&evil).is_err());
        assert!(evil.exists());
        assert!(update_memory_file(&evil, "cambio").is_err());
        assert!(
            forget_memory(
                &workspace
                    .join(".kitsune")
                    .join("memory")
                    .join("..")
                    .join("..")
                    .join("secreto.md")
            )
            .is_err()
        );
        assert!(evil.exists());
        let nested = state.join("memory").join("..").join("secreto.md");
        std::fs::write(state.join("secreto.md"), "no tocar").unwrap();
        assert!(forget_memory(&nested).is_err());
        assert!(state.join("secreto.md").exists());
        assert!(forget_memory(&state.join("otra").join("x.md")).is_err());

        // Olvidar por ruta permitida.
        forget_memory(&project_item.path).unwrap();
        assert!(!project_item.path.exists());
        assert!(forget_memory(&project_item.path).is_err());

        // Olvidar por id (sin distinguir mayúsculas).
        let found = forget_by_id(&workspace, &state, &global_item.id.to_uppercase()).unwrap();
        assert!(found);
        assert!(!global_item.path.exists());
        assert!(!forget_by_id(&workspace, &state, &global_item.id).unwrap());
        assert!(!forget_by_id(&workspace, &state, "  ").unwrap());
        assert!(list_memory(&workspace, &state).is_empty());

        let _ = std::fs::remove_dir_all(&workspace);
        let _ = std::fs::remove_dir_all(&state);
    }
}
