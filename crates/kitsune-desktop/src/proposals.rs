//! Aprendizaje tipo Hermes: propuestas de skills o recuerdos que el agente
//! genera a partir de un turno y que el usuario debe aprobar o rechazar.
//!
//! Las propuestas pendientes viven en `state_dir/proposals/pending/<id>.json`
//! y las ya procesadas (aprobadas o rechazadas) en
//! `state_dir/proposals/done/<id>.json`.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::memory;
use crate::skills;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalKind {
    Skill,
    Memory,
}

fn default_scope() -> String {
    "proyecto".to_string()
}

fn default_status() -> String {
    "pending".to_string()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Proposal {
    pub id: String,
    pub kind: ProposalKind,
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub when_to_use: String,
    #[serde(default)]
    pub body: String,
    #[serde(default = "default_scope")]
    pub scope: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub created_at: u64,
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub turn_id: u64,
    #[serde(default)]
    pub evidence: Vec<String>,
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(default = "default_status")]
    pub status: String,
}

/// Entrada de un turno terminado para derivar propuestas de aprendizaje.
#[derive(Clone, Copy, Debug)]
pub struct TurnLearningInput<'a> {
    pub session_id: &'a str,
    pub turn_id: u64,
    pub goal: &'a str,
    pub summary: &'a str,
    pub tools_used: &'a [String],
    pub files_touched: &'a [String],
    pub verified: bool,
    pub iterations: u32,
}

fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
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

/// Directorio raíz de propuestas dentro de `state_dir`.
pub fn proposals_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("proposals")
}

fn pending_path(state_dir: &Path, id: &str) -> PathBuf {
    proposals_dir(state_dir)
        .join("pending")
        .join(format!("{id}.json"))
}

fn done_path(state_dir: &Path, id: &str) -> PathBuf {
    proposals_dir(state_dir)
        .join("done")
        .join(format!("{id}.json"))
}

fn is_safe_proposal_id(id: &str) -> bool {
    if id.is_empty() || id.len() > 96 {
        return false;
    }
    if !id
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
    {
        return false;
    }
    if !id.chars().any(|ch| ch.is_ascii_alphanumeric()) {
        return false;
    }
    let lower = id.to_ascii_lowercase();
    if matches!(lower.as_str(), "con" | "prn" | "aux" | "nul") {
        return false;
    }
    let bytes = lower.as_bytes();
    if bytes.len() == 4 {
        let prefix = &lower[..3];
        if (prefix == "com" || prefix == "lpt") && bytes[3].is_ascii_digit() && bytes[3] != b'0' {
            return false;
        }
    }
    true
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

fn write_proposal(path: &Path, proposal: &Proposal) -> Result<(), String> {
    let json = serde_json::to_string_pretty(proposal)
        .map_err(|e| format!("No se pudo serializar la propuesta: {e}"))?;
    write_atomic(path, &json)
}

fn sort_proposals(list: &mut [Proposal]) {
    list.sort_by(|a, b| {
        b.created_at
            .cmp(&a.created_at)
            .then_with(|| a.id.cmp(&b.id))
    });
}

fn load_proposals_dir(dir: &Path) -> Vec<Proposal> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            let is_json = path
                .extension()
                .and_then(|ext| ext.to_str())
                .map(|ext| ext.eq_ignore_ascii_case("json"))
                .unwrap_or(false);
            is_json
                && std::fs::symlink_metadata(path)
                    .map(|meta| meta.file_type().is_file())
                    .unwrap_or(false)
        })
        .collect();
    paths.sort();
    let mut out: Vec<Proposal> = Vec::new();
    for path in paths {
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(mut proposal) = serde_json::from_str::<Proposal>(&raw) else {
            // Archivos corruptos se ignoran.
            continue;
        };
        if proposal.id.trim().is_empty() {
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                proposal.id = stem.to_string();
            }
        }
        out.push(proposal);
    }
    out
}

/// Propuestas pendientes, ordenadas de más reciente a más antigua.
pub fn list_pending(state_dir: &Path) -> Vec<Proposal> {
    let mut list = load_proposals_dir(&proposals_dir(state_dir).join("pending"));
    sort_proposals(&mut list);
    list
}

pub fn count_pending(state_dir: &Path) -> usize {
    list_pending(state_dir).len()
}

/// Todas las propuestas (pendientes y procesadas), por `created_at` descendente.
#[cfg(test)]
pub fn load_all(state_dir: &Path) -> Vec<Proposal> {
    let base = proposals_dir(state_dir);
    let mut list = load_proposals_dir(&base.join("pending"));
    list.extend(load_proposals_dir(&base.join("done")));
    sort_proposals(&mut list);
    list
}

fn contains_token_prefix(text: &str, prefix: &str, min_tail: usize) -> bool {
    if prefix.is_empty() {
        return false;
    }
    for (index, _) in text.match_indices(prefix) {
        let boundary_ok = text[..index]
            .chars()
            .next_back()
            .map(|ch| !ch.is_ascii_alphanumeric())
            .unwrap_or(true);
        if !boundary_ok {
            continue;
        }
        let tail = &text[index + prefix.len()..];
        let tail_len = tail
            .chars()
            .take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '_' || *ch == '-')
            .count();
        if tail_len >= min_tail {
            return true;
        }
    }
    false
}

fn contains_assignment(lower: &str, key: &str) -> bool {
    for (index, _) in lower.match_indices(key) {
        let boundary_ok = lower[..index]
            .chars()
            .next_back()
            .map(|ch| !(ch.is_ascii_alphanumeric() || ch == '_'))
            .unwrap_or(true);
        if !boundary_ok {
            continue;
        }
        let rest = &lower[index + key.len()..];
        let mut chars = rest.chars().peekable();
        while matches!(chars.peek(), Some(&ch) if ch.is_whitespace()) {
            chars.next();
        }
        let Some(separator) = chars.next() else {
            continue;
        };
        if separator != '=' && separator != ':' {
            continue;
        }
        while matches!(chars.peek(), Some(&ch) if ch.is_whitespace()) {
            chars.next();
        }
        if matches!(chars.peek(), Some(&'\'') | Some(&'"') | Some(&'`')) {
            chars.next();
        }
        let value: String = chars
            .take_while(|ch| !ch.is_whitespace() && *ch != ',' && *ch != ';')
            .collect();
        let value = value
            .trim_matches(|ch: char| matches!(ch, '\'' | '"' | '`' | ')' | ']' | '}' | '.' | ','));
        if value.chars().count() >= 4 && value.chars().any(|ch| ch.is_ascii_alphanumeric()) {
            return true;
        }
    }
    false
}

fn contains_bearer(lower: &str) -> bool {
    for (index, _) in lower.match_indices("bearer") {
        let boundary_ok = lower[..index]
            .chars()
            .next_back()
            .map(|ch| !ch.is_ascii_alphanumeric())
            .unwrap_or(true);
        if !boundary_ok {
            continue;
        }
        let rest = &lower[index + "bearer".len()..];
        let mut chars = rest.chars().peekable();
        let Some(first) = chars.next() else {
            continue;
        };
        if !first.is_whitespace() {
            continue;
        }
        while matches!(chars.peek(), Some(&ch) if ch.is_whitespace()) {
            chars.next();
        }
        let token_len = chars
            .take_while(|ch| {
                ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | '~' | '+' | '/' | '=')
            })
            .count();
        if token_len >= 12 {
            return true;
        }
    }
    false
}

/// Heurística para detectar secretos (claves API, tokens, contraseñas) en un
/// texto antes de guardarlo como propuesta.
pub fn secret_warning(text: &str) -> Option<String> {
    if text.trim().is_empty() {
        return None;
    }
    let lower = text.to_lowercase();

    if contains_token_prefix(text, "sk-", 8) {
        return Some("credencial con prefijo `sk-`".to_string());
    }
    if contains_token_prefix(&lower, "ghp_", 8)
        || contains_token_prefix(&lower, "github_pat_", 8)
        || contains_token_prefix(&lower, "gho_", 8)
        || contains_token_prefix(&lower, "ghs_", 8)
    {
        return Some("token de GitHub".to_string());
    }
    if contains_token_prefix(text, "AKIA", 8) {
        return Some("clave de acceso de AWS (`AKIA…`)".to_string());
    }
    if lower.contains("-----begin") && lower.contains("private key") {
        return Some("clave privada PEM".to_string());
    }
    for key in [
        "password",
        "passwd",
        "contraseña",
        "contrasena",
        "api_key",
        "apikey",
        "api-key",
        "token",
        "secret",
        "access_token",
        "client_secret",
    ] {
        if contains_assignment(&lower, key) {
            return Some(format!("posible credencial en `{key}=…`"));
        }
    }
    if contains_bearer(&lower) {
        return Some("token `Bearer …`".to_string());
    }
    None
}

fn bounded_slug(text: &str, max_chars: usize) -> String {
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
    let trimmed = out.trim_matches('-');
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let cut: String = trimmed.chars().take(max_chars).collect();
    let cut_clean = cut.trim_matches('-');
    // Si el corte parte una palabra por la mitad, se retrocede al último guion.
    let next_is_separator = trimmed
        .chars()
        .nth(max_chars)
        .map(|ch| ch == '-')
        .unwrap_or(false);
    if !next_is_separator {
        if let Some(index) = cut_clean.rfind('-') {
            let boundary = cut_clean[..index].trim_matches('-');
            if !boundary.is_empty() {
                return boundary.to_string();
            }
        }
    }
    cut_clean.to_string()
}

fn effective_memory_text<'a>(proposal: &'a Proposal) -> &'a str {
    if proposal.body.trim().is_empty() {
        proposal.description.as_str()
    } else {
        proposal.body.as_str()
    }
}

/// Registra una propuesta nueva en `pending/` tras validar y deduplicar.
pub fn submit(
    state_dir: &Path,
    workspace: &Path,
    mut proposal: Proposal,
) -> Result<Proposal, String> {
    let raw_name = proposal.name.trim().to_string();
    if raw_name.is_empty() {
        return Err("La propuesta necesita un nombre.".to_string());
    }
    let body = proposal
        .body
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .trim()
        .to_string();
    let body_chars = body.chars().count();
    if body_chars > 16_000 {
        return Err(format!(
            "El cuerpo de la propuesta ocupa {body_chars} caracteres y el máximo es 16000."
        ));
    }

    let name = match proposal.kind {
        ProposalKind::Skill => {
            let slug = skills::sanitize_slug(&raw_name).ok_or_else(|| {
                format!(
                    "Nombre de skill inválido: `{raw_name}`. Usa letras ASCII, números, guiones o guion bajo (máx. 48)."
                )
            })?;
            if body.is_empty() {
                return Err(
                    "La skill propuesta necesita un cuerpo (`body`) con instrucciones.".to_string(),
                );
            }
            slug
        }
        ProposalKind::Memory => collapse_ws(&raw_name),
    };

    let mut description = collapse_ws(&proposal.description);
    if description.is_empty() {
        description = body
            .lines()
            .map(|line| line.trim())
            .find(|line| !line.is_empty())
            .unwrap_or("")
            .to_string();
    }
    if description.is_empty() {
        return Err("La propuesta necesita una descripción o un cuerpo.".to_string());
    }
    let when_to_use = collapse_ws(&proposal.when_to_use);

    if proposal.kind == ProposalKind::Memory {
        let memory_text = if body.is_empty() {
            description.as_str()
        } else {
            body.as_str()
        };
        let memory_chars = memory_text.chars().count();
        if memory_chars > 1000 {
            return Err(format!(
                "El recuerdo propuesto ocupa {memory_chars} caracteres y el máximo es 1000."
            ));
        }
    }

    for (field, value) in [
        ("body", body.as_str()),
        ("description", description.as_str()),
        ("name", name.as_str()),
        ("when_to_use", when_to_use.as_str()),
    ] {
        if let Some(warning) = secret_warning(value) {
            return Err(format!(
                "La propuesta parece contener un secreto en `{field}` ({warning}); elimínalo antes de guardarla."
            ));
        }
    }

    let scope = match proposal.scope.trim().to_ascii_lowercase().as_str() {
        "global" => "global".to_string(),
        "usuario" | "user" => "usuario".to_string(),
        _ => "proyecto".to_string(),
    };
    let source = {
        let cleaned = collapse_ws(&proposal.source);
        if cleaned.is_empty() {
            "agente".to_string()
        } else {
            cleaned
        }
    };

    match proposal.kind {
        ProposalKind::Skill => {
            if skills::load_skills(workspace, state_dir)
                .iter()
                .any(|(meta, _)| {
                    let current = meta.name.trim();
                    current.eq_ignore_ascii_case(&name)
                        || skills::sanitize_slug(current)
                            .map(|slug| slug.eq_ignore_ascii_case(&name))
                            .unwrap_or(false)
                })
            {
                return Err(format!(
                    "Ya existe la skill `{name}`; no se creó duplicado."
                ));
            }
            if list_pending(state_dir).iter().any(|other| {
                other.kind == ProposalKind::Skill
                    && (other.name.trim().eq_ignore_ascii_case(&name)
                        || skills::sanitize_slug(&other.name)
                            .map(|slug| slug.eq_ignore_ascii_case(&name))
                            .unwrap_or(false))
            }) {
                return Err(format!(
                    "Ya existe una propuesta pendiente para la skill `{name}`; no se creó duplicado."
                ));
            }
        }
        ProposalKind::Memory => {
            let wanted = memory::normalize_text(if body.is_empty() {
                description.as_str()
            } else {
                body.as_str()
            });
            if memory::list_memory(workspace, state_dir)
                .iter()
                .any(|item| memory::normalize_text(&item.text) == wanted)
            {
                return Err(
                    "Ya existe un recuerdo equivalente en la memoria; no se creó duplicado."
                        .to_string(),
                );
            }
            if list_pending(state_dir).iter().any(|other| {
                other.kind == ProposalKind::Memory
                    && memory::normalize_text(effective_memory_text(other)) == wanted
            }) {
                return Err(
                    "Ya existe una propuesta pendiente para ese recuerdo; no se creó duplicado."
                        .to_string(),
                );
            }
        }
    }

    let now = now_epoch_secs();
    if proposal.created_at == 0 {
        proposal.created_at = now;
    }
    let trimmed_id = proposal.id.trim().to_string();
    if trimmed_id.is_empty() {
        let kind_slug = match proposal.kind {
            ProposalKind::Skill => "skill",
            ProposalKind::Memory => "memory",
        };
        let name_slug = {
            let bounded = bounded_slug(&name, 40);
            if bounded.is_empty() {
                "recuerdo".to_string()
            } else {
                bounded
            }
        };
        let base = format!("{kind_slug}-{name_slug}-{}", proposal.created_at);
        let mut id = base.clone();
        let mut suffix = 2u32;
        while pending_path(state_dir, &id).exists() || done_path(state_dir, &id).exists() {
            id = format!("{base}-{suffix}");
            suffix += 1;
            if suffix > 10_000 {
                break;
            }
        }
        proposal.id = id;
    } else {
        if !is_safe_proposal_id(&trimmed_id) {
            return Err(format!(
                "Identificador de propuesta inválido: `{trimmed_id}`."
            ));
        }
        if pending_path(state_dir, &trimmed_id).exists()
            || done_path(state_dir, &trimmed_id).exists()
        {
            return Err(format!(
                "Ya existe una propuesta con el identificador `{trimmed_id}`; no se creó duplicado."
            ));
        }
        proposal.id = trimmed_id;
    }

    proposal.name = name;
    proposal.description = description;
    proposal.when_to_use = when_to_use;
    proposal.body = body;
    proposal.scope = scope;
    proposal.source = source;
    proposal.status = "pending".to_string();

    let path = pending_path(state_dir, &proposal.id);
    write_proposal(&path, &proposal)?;
    Ok(proposal)
}

/// Aprueba una propuesta pendiente: crea la skill o el recuerdo reales, la
/// archiva en `done/` con estado `approved` y devuelve la ruta creada.
pub fn approve(state_dir: &Path, workspace: &Path, id: &str) -> Result<PathBuf, String> {
    let id = id.trim();
    if !is_safe_proposal_id(id) {
        return Err("Identificador de propuesta inválido.".to_string());
    }
    let pending = pending_path(state_dir, id);
    if !pending.is_file() {
        return Err(format!("La propuesta `{id}` no existe o ya fue procesada."));
    }
    let raw = std::fs::read_to_string(&pending)
        .map_err(|e| format!("No se pudo leer la propuesta `{id}`: {e}"))?;
    let mut proposal: Proposal = serde_json::from_str(&raw)
        .map_err(|e| format!("La propuesta `{id}` está corrupta: {e}"))?;

    let created_path = match proposal.kind {
        ProposalKind::Skill => skills::save_skill(
            workspace,
            state_dir,
            &proposal.scope,
            &proposal.name,
            &proposal.description,
            &proposal.when_to_use,
            &proposal.body,
        )?,
        ProposalKind::Memory => {
            let text = if proposal.body.trim().is_empty() {
                proposal.description.as_str()
            } else {
                proposal.body.as_str()
            };
            let item =
                memory::add_memory(workspace, state_dir, &proposal.scope, text, "propuesta")?;
            item.path
        }
    };

    proposal.status = "approved".to_string();
    let done = done_path(state_dir, id);
    write_proposal(&done, &proposal)?;
    let _ = std::fs::remove_file(&pending);
    Ok(created_path)
}

/// Rechaza una propuesta pendiente: la mueve a `done/` con estado `rejected`.
/// Si el archivo está corrupto o no se puede archivar, elimina el pendiente.
pub fn reject(state_dir: &Path, id: &str) -> Result<(), String> {
    let id = id.trim();
    if !is_safe_proposal_id(id) {
        return Err("Identificador de propuesta inválido.".to_string());
    }
    let pending = pending_path(state_dir, id);
    if !pending.is_file() {
        return Err(format!("La propuesta `{id}` no existe o ya fue procesada."));
    }
    let raw = std::fs::read_to_string(&pending)
        .map_err(|e| format!("No se pudo leer la propuesta `{id}`: {e}"))?;
    match serde_json::from_str::<Proposal>(&raw) {
        Ok(mut proposal) => {
            proposal.status = "rejected".to_string();
            let done = done_path(state_dir, id);
            if let Err(err) = write_proposal(&done, &proposal) {
                let _ = std::fs::remove_file(&pending);
                return Err(format!("No se pudo archivar la propuesta `{id}`: {err}"));
            }
            let _ = std::fs::remove_file(&pending);
            Ok(())
        }
        Err(_) => std::fs::remove_file(&pending)
            .map_err(|e| format!("No se pudo eliminar la propuesta corrupta `{id}`: {e}")),
    }
}

/// Genera propuestas deterministas (sin LLM) a partir de un turno verificado:
/// una skill reutilizable si hubo edición + verificación en varios pasos, y un
/// recuerdo si el objetivo expresa una preferencia o instrucción permanente.
pub fn propose_from_turn(
    workspace: &Path,
    state_dir: &Path,
    input: &TurnLearningInput,
) -> Vec<Proposal> {
    let now = now_epoch_secs();
    let goal = collapse_ws(input.goal);
    let mut created: Vec<Proposal> = Vec::new();

    let mut unique_tools: Vec<String> = Vec::new();
    for tool in input.tools_used {
        let cleaned = collapse_ws(tool);
        if cleaned.is_empty() {
            continue;
        }
        if !unique_tools
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(&cleaned))
        {
            unique_tools.push(cleaned);
        }
    }
    let mut unique_files: Vec<String> = Vec::new();
    for file in input.files_touched {
        let cleaned = collapse_ws(file);
        if cleaned.is_empty() {
            continue;
        }
        if !unique_files.iter().any(|existing| existing == &cleaned) {
            unique_files.push(cleaned);
        }
        if unique_files.len() >= 20 {
            break;
        }
    }

    let has_editor = input
        .tools_used
        .iter()
        .any(|tool| tool.trim() == "edit_file" || tool.trim() == "write_file");
    if input.verified && input.iterations >= 2 && !unique_files.is_empty() && has_editor {
        let name = {
            let slug = bounded_slug(&goal, 32);
            if slug.is_empty() {
                "tarea-verificada".to_string()
            } else {
                slug
            }
        };
        let summary_line = input
            .summary
            .lines()
            .map(|line| line.trim())
            .find(|line| !line.is_empty())
            .map(collapse_ws)
            .unwrap_or_default();
        let description = if !summary_line.is_empty() {
            truncate_chars(&summary_line, 140)
        } else if !goal.is_empty() {
            truncate_chars(&goal, 140)
        } else {
            format!("Tarea verificada en {} pasos", input.iterations)
        };
        let mut body = String::new();
        body.push_str("## Cuándo usarla\n");
        body.push_str(&truncate_chars(&goal, 400));
        body.push_str("\n\n## Pasos observados\n");
        for tool in &unique_tools {
            body.push_str(&format!("- {tool}\n"));
        }
        body.push_str("\n## Archivos tocados\n");
        for file in &unique_files {
            body.push_str(&format!("- {file}\n"));
        }
        body.push_str(&format!(
            "\n## Verificación\nEl turno terminó verificado ({} pasos).\n",
            input.iterations
        ));
        let mut evidence = unique_tools.clone();
        evidence.push("verificado".to_string());
        let proposal = Proposal {
            id: String::new(),
            kind: ProposalKind::Skill,
            name,
            description,
            when_to_use: truncate_chars(&goal, 200),
            body,
            scope: "proyecto".to_string(),
            source: "hook_turno".to_string(),
            created_at: now,
            session_id: input.session_id.to_string(),
            turn_id: input.turn_id,
            evidence,
            warnings: Vec::new(),
            status: "pending".to_string(),
        };
        if let Ok(saved) = submit(state_dir, workspace, proposal) {
            created.push(saved);
        }
    }

    let goal_lower = goal.to_lowercase();
    const CUES: [&str; 6] = [
        "recuerda",
        "siempre",
        "prefiero",
        "no uses",
        "usa siempre",
        "en este repo",
    ];
    if !goal.is_empty() && CUES.iter().any(|cue| goal_lower.contains(*cue)) {
        let name = {
            let slug = bounded_slug(&goal, 32);
            if slug.is_empty() {
                "recuerdo".to_string()
            } else {
                slug
            }
        };
        let proposal = Proposal {
            id: String::new(),
            kind: ProposalKind::Memory,
            name,
            description: truncate_chars(&goal, 140),
            when_to_use: String::new(),
            body: truncate_chars(&goal, 240),
            scope: "proyecto".to_string(),
            source: "hook_turno".to_string(),
            created_at: now,
            session_id: input.session_id.to_string(),
            turn_id: input.turn_id,
            evidence: Vec::new(),
            warnings: Vec::new(),
            status: "pending".to_string(),
        };
        if let Ok(saved) = submit(state_dir, workspace, proposal) {
            created.push(saved);
        }
    }

    created
}

/// Aviso breve para la UI sobre propuestas pendientes (vacío si no hay).
#[cfg(test)]
pub fn format_pending_notice(pending: usize) -> String {
    match pending {
        0 => String::new(),
        1 => "1 propuesta de aprendizaje pendiente de revisión.".to_string(),
        n => format!("{n} propuestas de aprendizaje pendientes de revisión."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kitsune-v2-proposals-{tag}-{}-{}",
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

    fn skill_proposal(name: &str, body: &str) -> Proposal {
        Proposal {
            id: String::new(),
            kind: ProposalKind::Skill,
            name: name.to_string(),
            description: "Revisa pull requests".to_string(),
            when_to_use: "cuando el usuario pida revisar un PR".to_string(),
            body: body.to_string(),
            scope: "proyecto".to_string(),
            source: "agente".to_string(),
            created_at: 0,
            session_id: "ses-1".to_string(),
            turn_id: 3,
            evidence: Vec::new(),
            warnings: Vec::new(),
            status: String::new(),
        }
    }

    fn memory_proposal(name: &str, description: &str, body: &str) -> Proposal {
        Proposal {
            id: String::new(),
            kind: ProposalKind::Memory,
            name: name.to_string(),
            description: description.to_string(),
            when_to_use: String::new(),
            body: body.to_string(),
            scope: "proyecto".to_string(),
            source: "agente".to_string(),
            created_at: 0,
            session_id: "ses-1".to_string(),
            turn_id: 4,
            evidence: Vec::new(),
            warnings: Vec::new(),
            status: String::new(),
        }
    }

    #[test]
    fn secret_warning_detecta_patrones() {
        for text in [
            "usa sk-abcdefghijklmnop1234 para llamar a la API",
            "token ghp_abcdefghijklmnopqrstuvwxyz0123456789",
            "github_pat_11ABCDEFG0123456789_abcdefghijklmnop",
            "AKIAIOSFODNN7EXAMPLE",
            "-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEA...",
            "password=hunter2",
            "api_key=abcd1234efgh",
            "token=abcd1234",
            "Authorization: Bearer abcdefghijklmnopqrstuvwxyz",
            "api_key = 'secreto123'",
        ] {
            assert!(secret_warning(text).is_some(), "debería detectar: {text}");
        }
        for text in [
            "Revisa el diff y ejecuta las pruebas",
            "sk- corto",
            "el token es corto",
            "descripción normal con dos puntos: nada",
        ] {
            assert!(
                secret_warning(text).is_none(),
                "no debería detectar: {text}"
            );
        }
    }

    #[test]
    fn submit_valida_deduplica_y_archiva() {
        let workspace = temp_dir("ws");
        let state = temp_dir("state");

        let submitted = submit(
            &state,
            &workspace,
            skill_proposal("Revisar PRs", "## Pasos\n- Leer el diff\n"),
        )
        .unwrap();
        assert_eq!(submitted.name, "revisar-prs");
        assert_eq!(submitted.status, "pending");
        assert_eq!(submitted.source, "agente");
        assert_eq!(submitted.scope, "proyecto");
        assert!(submitted.created_at > 0);
        assert!(submitted.id.starts_with("skill-revisar-prs-"));
        assert_eq!(proposals_dir(&state), state.join("proposals"));
        let pending_file = state
            .join("proposals")
            .join("pending")
            .join(format!("{}.json", submitted.id));
        assert!(pending_file.is_file());
        assert_eq!(count_pending(&state), 1);
        assert_eq!(list_pending(&state).len(), 1);
        assert_eq!(list_pending(&state)[0].id, submitted.id);

        // Duplicado pendiente (misma skill, distinta capitalización).
        let dup = submit(
            &state,
            &workspace,
            skill_proposal("REVISAR-PRS", "otro cuerpo"),
        )
        .unwrap_err();
        assert!(dup.contains("Ya existe"), "{dup}");
        assert!(dup.contains("no se creó duplicado"), "{dup}");

        // Nombre inválido.
        assert!(submit(&state, &workspace, skill_proposal("..", "cuerpo")).is_err());
        assert!(submit(&state, &workspace, skill_proposal("mal nombre", "")).is_err());

        // Secreto.
        let secret_err = submit(
            &state,
            &workspace,
            skill_proposal("con-secreto", "Usa api_key=abcd1234efgh para todo"),
        )
        .unwrap_err();
        assert!(
            secret_err.starts_with("La propuesta parece contener un secreto"),
            "{secret_err}"
        );
        let secret_err = submit(
            &state,
            &workspace,
            memory_proposal("nota", "incluye sk-abcdefghijklmnop1234", "cuerpo"),
        )
        .unwrap_err();
        assert!(secret_err.contains("secreto"), "{secret_err}");

        // Descripción vacía => primera línea del body.
        let mut no_desc = skill_proposal("formatear", "\nPrimera línea del cuerpo\nMás detalle");
        no_desc.description = String::new();
        no_desc.scope = "global".to_string();
        let formatted = submit(&state, &workspace, no_desc).unwrap();
        assert_eq!(formatted.description, "Primera línea del cuerpo");
        assert_eq!(formatted.scope, "global");
        assert_eq!(count_pending(&state), 2);

        // Archivos corruptos ignorados.
        std::fs::write(
            state.join("proposals").join("pending").join("roto.json"),
            "{ no es json",
        )
        .unwrap();
        assert_eq!(count_pending(&state), 2);

        let _ = std::fs::remove_dir_all(&workspace);
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn aprobar_skill_y_memoria_y_rechazar() {
        let workspace = temp_dir("ws");
        let state = temp_dir("state");

        // Aprobar skill => SKILL.md real y archivada en done/.
        let skill = submit(
            &state,
            &workspace,
            skill_proposal("revisar-prs", "## Pasos\n1. Leer el diff\n"),
        )
        .unwrap();
        let created = approve(&state, &workspace, &skill.id).unwrap();
        assert_eq!(
            created,
            workspace
                .join(".kitsune")
                .join("skills")
                .join("revisar-prs")
                .join("SKILL.md")
        );
        assert!(created.is_file());
        let (meta, body) = skills::read_skill(&workspace, &state, "revisar-prs").unwrap();
        assert_eq!(meta.description, "Revisa pull requests");
        assert_eq!(meta.when_to_use, "cuando el usuario pida revisar un PR");
        assert!(body.contains("1. Leer el diff"));
        let done_file = state
            .join("proposals")
            .join("done")
            .join(format!("{}.json", skill.id));
        assert!(done_file.is_file());
        assert!(
            !state
                .join("proposals")
                .join("pending")
                .join(format!("{}.json", skill.id))
                .exists()
        );
        let done: Proposal =
            serde_json::from_str(&std::fs::read_to_string(&done_file).unwrap()).unwrap();
        assert_eq!(done.status, "approved");
        assert_eq!(count_pending(&state), 0);
        assert_eq!(load_all(&state).len(), 1);
        // Aprobar dos veces falla.
        assert!(approve(&state, &workspace, &skill.id).is_err());

        // No se puede volver a proponer una skill que ya existe.
        let dup_skill = submit(
            &state,
            &workspace,
            skill_proposal("revisar-prs", "otra cosa"),
        )
        .unwrap_err();
        assert!(dup_skill.contains("Ya existe"), "{dup_skill}");

        // Aprobar recuerdo => aparece en list_memory con source "propuesta".
        let mem = submit(
            &state,
            &workspace,
            memory_proposal(
                "estilo de respuestas",
                "Prefiero respuestas concisas en español",
                "Prefiero respuestas concisas en español.",
            ),
        )
        .unwrap();
        let mem_path = approve(&state, &workspace, &mem.id).unwrap();
        assert!(mem_path.starts_with(workspace.join(".kitsune").join("memory")));
        assert!(mem_path.is_file());
        let items = memory::list_memory(&workspace, &state);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].text, "Prefiero respuestas concisas en español.");
        assert_eq!(items[0].source, "propuesta");
        assert_eq!(items[0].scope, "proyecto");

        // Duplicado contra la memoria existente.
        let dup_mem = submit(
            &state,
            &workspace,
            memory_proposal(
                "otro-nombre",
                "Prefiero respuestas concisas en español",
                "  prefiero   RESPUESTAS concisas en español. ",
            ),
        )
        .unwrap_err();
        assert!(dup_mem.contains("Ya existe"), "{dup_mem}");
        assert!(dup_mem.contains("no se creó duplicado"), "{dup_mem}");

        // Recuerdo con body vacío usa la descripción al aprobar.
        let mut empty_body = memory_proposal("tabs", "Usar tabs siempre en este repo", "");
        empty_body.scope = "global".to_string();
        let empty_mem = submit(&state, &workspace, empty_body).unwrap();
        let path = approve(&state, &workspace, &empty_mem.id).unwrap();
        assert!(path.starts_with(state.join("memory")));
        let items = memory::list_memory(&workspace, &state);
        assert!(items.iter().any(
            |item| item.text == "Usar tabs siempre en este repo" && item.source == "propuesta"
        ));

        // Rechazar mueve a done con estado rejected.
        let rejected = submit(
            &state,
            &workspace,
            skill_proposal("formatear-codigo", "## Pasos\n- cargo fmt\n"),
        )
        .unwrap();
        reject(&state, &rejected.id).unwrap();
        assert!(
            !state
                .join("proposals")
                .join("pending")
                .join(format!("{}.json", rejected.id))
                .exists()
        );
        let done_rejected: Proposal = serde_json::from_str(
            &std::fs::read_to_string(
                state
                    .join("proposals")
                    .join("done")
                    .join(format!("{}.json", rejected.id)),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(done_rejected.status, "rejected");
        assert!(reject(&state, &rejected.id).is_err());
        assert!(
            !skills::load_skills(&workspace, &state)
                .iter()
                .any(|(meta, _)| meta.name == "formatear-codigo")
        );

        // Rechazar corrupto elimina el pendiente (y approve con id inválido falla).
        std::fs::write(
            state
                .join("proposals")
                .join("pending")
                .join("corrupta.json"),
            "{ roto",
        )
        .unwrap();
        reject(&state, "corrupta").unwrap();
        assert!(
            !state
                .join("proposals")
                .join("pending")
                .join("corrupta.json")
                .exists()
        );
        assert!(approve(&state, &workspace, "../fuera").is_err());
        assert!(reject(&state, "no-existe").is_err());

        // Aviso de pendientes.
        assert_eq!(format_pending_notice(0), "");
        assert!(format_pending_notice(1).contains("1 propuesta"));
        assert!(format_pending_notice(3).contains("3 propuestas"));

        let _ = std::fs::remove_dir_all(&workspace);
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn propose_from_turn_genera_skill_y_memoria() {
        let workspace = temp_dir("ws");
        let state = temp_dir("state");

        // Turno verificado con ediciones => skill (sin palabra clave de memoria).
        let tools = vec![
            "read_file".to_string(),
            "edit_file".to_string(),
            "edit_file".to_string(),
            "exec_shell".to_string(),
        ];
        let files = vec!["src/a.rs".to_string(), "src/b.rs".to_string()];
        let input = TurnLearningInput {
            session_id: "ses-9",
            turn_id: 7,
            goal: "Revisar PRs antes de fusionar",
            summary: "Revisé el diff y verifiqué las pruebas.\nDetalle extra que no va en la descripción",
            tools_used: &tools,
            files_touched: &files,
            verified: true,
            iterations: 3,
        };
        let created = propose_from_turn(&workspace, &state, &input);
        assert_eq!(created.len(), 1);
        let skill = &created[0];
        assert_eq!(skill.kind, ProposalKind::Skill);
        assert_eq!(skill.source, "hook_turno");
        assert_eq!(skill.scope, "proyecto");
        assert_eq!(skill.name, "revisar-prs-antes-de-fusionar");
        assert_eq!(skill.description, "Revisé el diff y verifiqué las pruebas.");
        assert_eq!(skill.when_to_use, "Revisar PRs antes de fusionar");
        assert_eq!(
            skill.evidence,
            vec![
                "read_file".to_string(),
                "edit_file".to_string(),
                "exec_shell".to_string(),
                "verificado".to_string()
            ]
        );
        assert_eq!(skill.session_id, "ses-9");
        assert_eq!(skill.turn_id, 7);
        assert!(skill.body.contains("## Cuándo usarla"));
        assert!(skill.body.contains("Revisar PRs antes de fusionar"));
        assert!(
            skill
                .body
                .contains("## Pasos observados\n- read_file\n- edit_file\n- exec_shell\n")
        );
        assert!(
            skill
                .body
                .contains("## Archivos tocados\n- src/a.rs\n- src/b.rs\n")
        );
        assert!(
            skill
                .body
                .contains("## Verificación\nEl turno terminó verificado (3 pasos).")
        );
        // Solo una aparición de edit_file en los pasos.
        assert_eq!(skill.body.matches("- edit_file").count(), 1);

        // Repetir el mismo turno no duplica (dedupe contra pendientes).
        assert!(propose_from_turn(&workspace, &state, &input).is_empty());

        // Turno no verificado con palabra clave => solo memoria.
        let memory_input = TurnLearningInput {
            session_id: "ses-9",
            turn_id: 8,
            goal: "Prefiero usar tabs en este repo",
            summary: "El usuario indicó su preferencia de indentación.",
            tools_used: &[],
            files_touched: &[],
            verified: false,
            iterations: 1,
        };
        let created = propose_from_turn(&workspace, &state, &memory_input);
        assert_eq!(created.len(), 1);
        let mem = &created[0];
        assert_eq!(mem.kind, ProposalKind::Memory);
        assert_eq!(mem.source, "hook_turno");
        assert_eq!(mem.scope, "proyecto");
        assert_eq!(mem.name, "prefiero-usar-tabs-en-este-repo");
        assert_eq!(mem.description, "Prefiero usar tabs en este repo");
        assert_eq!(mem.body, "Prefiero usar tabs en este repo");

        // Turno con ambos disparadores => una skill y una memoria.
        let both_tools = vec!["write_file".to_string(), "exec_shell".to_string()];
        let both_files = vec!["src/lib.rs".to_string()];
        let both_input = TurnLearningInput {
            session_id: "ses-10",
            turn_id: 1,
            goal: "Recuerda que siempre debemos ejecutar las pruebas antes de fusionar",
            summary: "",
            tools_used: &both_tools,
            files_touched: &both_files,
            verified: true,
            iterations: 2,
        };
        let both = propose_from_turn(&workspace, &state, &both_input);
        assert_eq!(both.len(), 2);
        assert_eq!(
            both.iter()
                .filter(|p| p.kind == ProposalKind::Skill)
                .count(),
            1
        );
        assert_eq!(
            both.iter()
                .filter(|p| p.kind == ProposalKind::Memory)
                .count(),
            1
        );
        let both_skill = both.iter().find(|p| p.kind == ProposalKind::Skill).unwrap();
        assert_eq!(
            both_skill.description,
            "Recuerda que siempre debemos ejecutar las pruebas antes de fusionar"
        );
        let both_mem = both
            .iter()
            .find(|p| p.kind == ProposalKind::Memory)
            .unwrap();
        assert_eq!(
            both_mem.body,
            "Recuerda que siempre debemos ejecutar las pruebas antes de fusionar"
        );

        // Verificado pero con una sola iteración o sin herramientas de edición => nada.
        let short_tools = vec!["write_file".to_string()];
        let short_files = vec!["README.md".to_string()];
        let no_edit = TurnLearningInput {
            session_id: "ses-11",
            turn_id: 2,
            goal: "Ajustar el formato del README",
            summary: "Listo",
            tools_used: &short_tools,
            files_touched: &short_files,
            verified: true,
            iterations: 1,
        };
        assert!(propose_from_turn(&workspace, &state, &no_edit).is_empty());
        let read_tools = vec!["read_file".to_string()];
        let read_files = vec!["README.md".to_string()];
        let read_only = TurnLearningInput {
            session_id: "ses-11",
            turn_id: 3,
            goal: "Ajustar el formato del README",
            summary: "Listo",
            tools_used: &read_tools,
            files_touched: &read_files,
            verified: true,
            iterations: 4,
        };
        assert!(propose_from_turn(&workspace, &state, &read_only).is_empty());

        let _ = std::fs::remove_dir_all(&workspace);
        let _ = std::fs::remove_dir_all(&state);
    }
}
