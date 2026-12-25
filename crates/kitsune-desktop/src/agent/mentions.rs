//! Expansión de menciones `@ruta` del composer: adjunta el contenido de los
//! archivos referenciados al mensaje que recibe el modelo, con jail de
//! workspace, límites de tamaño y vallas de código seguras.
//!
//! Para ahorrar tokens sin perder capacidad de comprensión, los archivos
//! grandes se inyectan como vista previa (cabeza + cola, y un resumen ligero
//! de símbolos en archivos fuente) indicando siempre cómo leer el resto con
//! `read_file`/`grep`.

use std::path::{Component, Path, PathBuf};

use crate::blood::compressor::estimate_tokens;

/// Máximo de archivos adjuntados por mensaje.
pub const MAX_MENTION_FILES: usize = 8;
/// Máximo de caracteres por archivo adjuntado (~1.5k tokens).
pub const MAX_CHARS_PER_FILE: usize = 6_000;
/// Máximo de caracteres totales adjuntados (~6k tokens).
pub const MAX_TOTAL_CHARS: usize = 24_000;
/// Máximo de líneas por archivo antes de pasar a vista previa cabeza+cola.
pub const MAX_LINES_PER_FILE: usize = 160;
/// Tamaño máximo del archivo en disco para considerarlo legible.
const MAX_FILE_BYTES: u64 = 512_000;
/// Reserva de chars dentro del presupuesto para marcadores de truncado.
const TRUNCATION_MARKER_RESERVE: usize = 260;
/// Máximo de declaraciones listadas en el resumen de símbolos.
const MAX_OUTLINE_ENTRIES: usize = 60;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MentionExpansion {
    /// Texto original con el bloque de contexto adjunto (o el original si no hay menciones).
    pub prompt: String,
    /// Rutas relativas normalizadas de los archivos adjuntados.
    pub files: Vec<String>,
    /// Tokens estimados que ocupa el bloque adjunto.
    pub context_tokens: usize,
}

/// Extrae las menciones `@ruta` (o `@"ruta con espacios"`) de un texto.
/// Ignora correos electrónicos (`a@b`) y tokens `@` vacíos; elimina
/// puntuación final pegada (`@src/lib.rs,` → `src/lib.rs`).
pub fn extract_mentions(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let (byte_idx, ch) = chars[i];
        if ch != '@' {
            i += 1;
            continue;
        }
        let prev_ok = if i == 0 {
            true
        } else {
            let prev = chars[i - 1].1;
            prev.is_whitespace() || matches!(prev, '(' | '[' | '{' | '"' | '\'' | '`')
        };
        if !prev_ok {
            i += 1;
            continue;
        }
        // `@"ruta con espacios"`
        if i + 1 < chars.len() && chars[i + 1].1 == '"' {
            if let Some(end_rel) = chars[i + 2..].iter().position(|(_, c)| *c == '"') {
                let start = chars[i + 2].0;
                let end = chars[i + 2 + end_rel].0;
                push_unique(&mut out, &text[start..end]);
                i = i + 2 + end_rel + 1;
                continue;
            }
            i += 1;
            continue;
        }
        let start = chars.get(i + 1).map(|(b, _)| *b).unwrap_or(text.len());
        let mut j = i + 1;
        while j < chars.len() && !chars[j].1.is_whitespace() {
            j += 1;
        }
        let end = chars.get(j).map(|(b, _)| *b).unwrap_or(text.len());
        let raw = text[start..end].trim_end_matches([',', ';', ':', '!', '?', ')', ']', '}', '.']);
        push_unique(&mut out, raw);
        i = j;
        let _ = byte_idx;
    }
    out
}

fn push_unique(out: &mut Vec<String>, raw: &str) {
    let cleaned = raw.trim();
    if cleaned.is_empty() {
        return;
    }
    if !out.iter().any(|existing| existing == cleaned) {
        out.push(cleaned.to_string());
    }
}

/// Normaliza una ruta relativa segura dentro del workspace. Devuelve `None`
/// si es vacía, absoluta, tiene `..`, prefijo de unidad o ruta inválida.
pub fn safe_relative_path(raw: &str) -> Option<String> {
    let cleaned = raw.trim().replace('\\', "/");
    if cleaned.is_empty() || cleaned.starts_with('/') || cleaned.contains(':') {
        return None;
    }
    let mut cleaned = cleaned.as_str();
    while let Some(rest) = cleaned.strip_prefix("./") {
        cleaned = rest;
    }
    if cleaned.is_empty() {
        return None;
    }
    let rel = PathBuf::from(cleaned);
    if rel.is_absolute() {
        return None;
    }
    for comp in rel.components() {
        match comp {
            Component::Normal(_) | Component::CurDir => {}
            _ => return None,
        }
    }
    let normalized = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/");
    if normalized.is_empty() {
        None
    } else {
        Some(normalized)
    }
}

/// Resuelve una ruta relativa al workspace verificando que el archivo real
/// (tras canonicalizar) siga dentro de la raíz del workspace.
pub fn resolve_workspace_file(workspace: &Path, rel: &str) -> Option<PathBuf> {
    let safe = safe_relative_path(rel)?;
    let root = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    let candidate = root.join(&safe);
    let real = std::fs::canonicalize(&candidate).ok()?;
    if !real.starts_with(&root) {
        return None;
    }
    let meta = std::fs::metadata(&real).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_FILE_BYTES {
        return None;
    }
    Some(real)
}

fn read_mention_text(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    decode_mention_bytes(&bytes)
}

/// Decodifica bytes de un archivo descartando binarios (NUL/controles) y
/// blobs con UTF-8 inválido mayoritario; tolera algún byte inválido aislado.
fn decode_mention_bytes(bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() || bytes.contains(&0) || looks_binary(bytes) {
        return None;
    }
    let decoded = match std::str::from_utf8(bytes) {
        Ok(text) => text.to_string(),
        Err(_) => {
            let lossy = String::from_utf8_lossy(bytes).into_owned();
            let total = lossy.chars().count().max(1);
            let bad = lossy.chars().filter(|c| *c == '\u{FFFD}').count();
            if bad == 0 || bad > 8 || bad * 50 > total {
                return None;
            }
            lossy
        }
    };
    if decoded.trim().is_empty() {
        None
    } else {
        Some(decoded)
    }
}

fn looks_binary(bytes: &[u8]) -> bool {
    let sample = &bytes[..bytes.len().min(4096)];
    if sample.is_empty() {
        return false;
    }
    let control = sample
        .iter()
        .filter(|b| **b < 0x09 || (**b >= 0x0E && **b < 0x20) || **b == 0x7F)
        .count();
    control * 10 > sample.len()
}

fn language_for(path: &str) -> &'static str {
    let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "rs" => "rust",
        "ts" => "typescript",
        "tsx" => "tsx",
        "js" | "mjs" | "cjs" => "javascript",
        "jsx" => "jsx",
        "py" => "python",
        "json" => "json",
        "toml" => "toml",
        "yaml" | "yml" => "yaml",
        "md" => "markdown",
        "html" | "htm" => "html",
        "css" => "css",
        "sh" | "bash" | "zsh" | "ps1" => "bash",
        "sql" => "sql",
        "c" | "h" => "c",
        "cpp" | "cc" | "hpp" | "hxx" => "cpp",
        "cs" => "csharp",
        "go" => "go",
        "java" => "java",
        "kt" => "kotlin",
        "rb" => "ruby",
        "php" => "php",
        "swift" => "swift",
        "xml" => "xml",
        "slint" => "slint",
        _ => "",
    }
}

fn is_source_path(path: &str) -> bool {
    let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    matches!(
        ext.as_str(),
        "rs" | "ts"
            | "tsx"
            | "js"
            | "mjs"
            | "cjs"
            | "jsx"
            | "py"
            | "go"
            | "java"
            | "kt"
            | "cs"
            | "c"
            | "h"
            | "cpp"
            | "cc"
            | "hpp"
            | "hxx"
            | "rb"
            | "php"
            | "swift"
            | "slint"
            | "dart"
            | "scala"
    )
}

fn take_prefix_chars(s: &str, max_chars: usize) -> &str {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}

fn take_suffix_chars(s: &str, max_chars: usize) -> &str {
    let total = s.chars().count();
    if total <= max_chars {
        return s;
    }
    match s.char_indices().nth(total - max_chars) {
        Some((idx, _)) => &s[idx..],
        None => s,
    }
}

/// Elige una valla de código que no colisione con el contenido adjunto.
fn fence_for(content: &str) -> String {
    let mut longest = 0usize;
    let mut run = 0usize;
    for ch in content.chars() {
        if ch == '`' {
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }
    "`".repeat(longest.max(2) + 1)
}

struct FilePreview {
    body: String,
    truncated: bool,
    omitted_lines: usize,
    omitted_chars: usize,
    total_lines: usize,
    total_chars: usize,
}

/// Construye el cuerpo a inyectar para un archivo. Si cabe en el presupuesto
/// devuelve el contenido exacto (comportamiento histórico); si no, genera una
/// vista previa cabeza+cola (con resumen de símbolos en código fuente) que
/// respeta `budget_chars`.
fn build_preview(safe: &str, content: &str, budget_chars: usize) -> FilePreview {
    let total_chars = content.chars().count();
    let total_lines = content.lines().count();
    if total_chars <= budget_chars && total_lines <= MAX_LINES_PER_FILE {
        return FilePreview {
            body: content.to_string(),
            truncated: false,
            omitted_lines: 0,
            omitted_chars: 0,
            total_lines,
            total_chars,
        };
    }

    let source = is_source_path(safe);
    let available = budget_chars.saturating_sub(TRUNCATION_MARKER_RESERVE);
    if available < 240 {
        let head_budget = budget_chars.saturating_sub(120).max(1);
        let head = take_prefix_chars(content, head_budget).to_string();
        let omitted_chars = total_chars.saturating_sub(head.chars().count());
        let body = format!(
            "{head}\n... (archivo truncado: ~{omitted_chars} chars omitidos; usa read_file/grep para el resto)"
        );
        return FilePreview {
            body,
            truncated: true,
            omitted_lines: 0,
            omitted_chars,
            total_lines,
            total_chars,
        };
    }

    let head_cap = available * 45 / 100;
    let outline_cap = if source { available * 20 / 100 } else { 0 };
    let tail_cap = available.saturating_sub(head_cap + outline_cap).max(1);

    let lines: Vec<&str> = content.lines().collect();
    let head_line_cap = (MAX_LINES_PER_FILE * 2 / 5).max(1);
    let tail_line_cap = (MAX_LINES_PER_FILE / 3).max(1);

    let mut head_count = 0usize;
    let mut head_chars = 0usize;
    while head_count < lines.len() && head_count < head_line_cap {
        let idx = head_count;
        let line_chars = lines[idx].chars().count();
        let cost = line_chars + 1;
        if head_count == 0 {
            if line_chars > head_cap {
                break;
            }
        } else if head_chars + cost > head_cap {
            break;
        }
        head_chars += cost;
        head_count += 1;
    }

    let head_text = if head_count > 0 {
        lines[..head_count].join("\n")
    } else if let Some(first) = lines.first() {
        take_prefix_chars(first, head_cap).to_string()
    } else {
        String::new()
    };
    let head_end_line = if head_count > 0 {
        head_count
    } else if lines.is_empty() {
        0
    } else {
        1
    };
    let single_huge_line = head_count == 0 && lines.len() == 1;

    let mut tail_count = 0usize;
    let mut tail_chars = 0usize;
    while lines.len().saturating_sub(tail_count) > head_end_line && tail_count < tail_line_cap {
        let idx = lines.len() - 1 - tail_count;
        let line_chars = lines[idx].chars().count();
        let cost = line_chars + 1;
        if tail_count == 0 {
            if line_chars > tail_cap {
                break;
            }
        } else if tail_chars + cost > tail_cap {
            break;
        }
        tail_chars += cost;
        tail_count += 1;
    }

    let (tail_text, tail_start_line) = if tail_count > 0 {
        let start = lines.len() - tail_count;
        (lines[start..].join("\n"), start)
    } else if single_huge_line {
        (take_suffix_chars(lines[0], tail_cap).to_string(), 1)
    } else if lines.len() > head_end_line {
        let last = lines.len() - 1;
        (take_suffix_chars(lines[last], tail_cap).to_string(), last)
    } else {
        (String::new(), lines.len())
    };

    let head_actual = head_text.chars().count();
    let tail_actual = tail_text.chars().count();
    let omitted_lines = tail_start_line.saturating_sub(head_end_line);
    let omitted_chars = total_chars.saturating_sub(head_actual + tail_actual);
    let count_text = if omitted_lines > 0 {
        format!("{omitted_lines} líneas / ~{omitted_chars} chars omitidos")
    } else {
        format!("~{omitted_chars} chars omitidos")
    };

    let mut body = String::with_capacity(budget_chars.min(total_chars) + 256);
    if !head_text.is_empty() {
        body.push_str(head_text.trim_end_matches('\n'));
        body.push('\n');
    }
    body.push_str(&format!(
        "... (archivo truncado: {count_text}; usa read_file/grep para el resto)\n"
    ));
    if source && omitted_lines > 0 && outline_cap >= 80 {
        let omitted_slice = &lines[head_end_line..tail_start_line];
        let outline = build_outline(safe, omitted_slice, head_end_line + 1, outline_cap);
        if !outline.is_empty() {
            body.push_str("... resumen de símbolos omitidos (línea: declaración):\n");
            body.push_str(&outline);
            if !outline.ends_with('\n') {
                body.push('\n');
            }
        }
    }
    if !tail_text.is_empty() {
        if omitted_lines > 0 {
            body.push_str(&format!(
                "... (continúa en la línea {})\n",
                tail_start_line + 1
            ));
        }
        body.push_str(&tail_text);
    }

    FilePreview {
        body,
        truncated: true,
        omitted_lines,
        omitted_chars,
        total_lines,
        total_chars,
    }
}

fn build_outline(path: &str, omitted: &[&str], first_line_no: usize, max_chars: usize) -> String {
    let mut out = String::new();
    let mut used_chars = 0usize;
    let mut entries = 0usize;
    for (offset, raw_line) in omitted.iter().enumerate() {
        if entries >= MAX_OUTLINE_ENTRIES {
            break;
        }
        if !is_declaration_line(path, raw_line) {
            continue;
        }
        let line_no = first_line_no + offset;
        let declaration = take_prefix_chars(raw_line.trim(), 140);
        let entry = format!("{line_no}: {declaration}\n");
        let entry_chars = entry.chars().count();
        if used_chars + entry_chars > max_chars {
            break;
        }
        out.push_str(&entry);
        used_chars += entry_chars;
        entries += 1;
    }
    out
}

fn is_declaration_line(path: &str, line: &str) -> bool {
    let trimmed = line.trim_start();
    if trimmed.is_empty()
        || trimmed.starts_with("//")
        || trimmed.starts_with('#')
        || trimmed.starts_with("/*")
        || trimmed.starts_with('*')
        || trimmed.starts_with("<!--")
        || trimmed.starts_with('@')
    {
        return false;
    }
    let mut rest = trimmed;
    loop {
        let stripped: Option<&str> = if let Some(after) = rest.strip_prefix("pub(") {
            after.find(')').map(|idx| after[idx + 1..].trim_start())
        } else if let Some(after) = rest.strip_prefix("pub ") {
            Some(after.trim_start())
        } else if let Some(after) = rest.strip_prefix("export ") {
            Some(after.trim_start())
        } else if let Some(after) = rest.strip_prefix("async ") {
            Some(after.trim_start())
        } else if let Some(after) = rest.strip_prefix("unsafe ") {
            Some(after.trim_start())
        } else if let Some(after) = rest.strip_prefix("default ") {
            Some(after.trim_start())
        } else if let Some(after) = rest.strip_prefix("public ") {
            Some(after.trim_start())
        } else if let Some(after) = rest.strip_prefix("private ") {
            Some(after.trim_start())
        } else if let Some(after) = rest.strip_prefix("protected ") {
            Some(after.trim_start())
        } else if let Some(after) = rest.strip_prefix("internal ") {
            Some(after.trim_start())
        } else if let Some(after) = rest.strip_prefix("final ") {
            Some(after.trim_start())
        } else if let Some(after) = rest.strip_prefix("abstract ") {
            Some(after.trim_start())
        } else if let Some(after) = rest.strip_prefix("sealed ") {
            Some(after.trim_start())
        } else if let Some(after) = rest.strip_prefix("open ") {
            Some(after.trim_start())
        } else if let Some(after) = rest.strip_prefix("virtual ") {
            Some(after.trim_start())
        } else if let Some(after) = rest.strip_prefix("inline ") {
            Some(after.trim_start())
        } else if let Some(after) = rest.strip_prefix("extern ") {
            Some(after.trim_start())
        } else {
            None
        };
        match stripped {
            Some(next) if !next.is_empty() && next.len() < rest.len() => rest = next,
            _ => break,
        }
    }
    const KEYWORDS: &[&str] = &[
        "fn",
        "struct",
        "enum",
        "trait",
        "impl",
        "mod",
        "type",
        "const",
        "static",
        "macro_rules!",
        "def",
        "class",
        "function",
        "interface",
        "func",
        "package",
        "protocol",
        "extension",
        "component",
        "global",
        "callback",
        "union",
        "record",
        "typedef",
        "template",
        "namespace",
        "module",
        "object",
        "actor",
        "service",
    ];
    for kw in KEYWORDS {
        if let Some(after) = rest.strip_prefix(kw) {
            let suffix_ok = if kw.ends_with('!') {
                true
            } else {
                after
                    .chars()
                    .next()
                    .map(|c| !(c.is_alphanumeric() || c == '_'))
                    .unwrap_or(true)
            };
            if suffix_ok {
                return true;
            }
        }
    }
    let _ = path;
    false
}

/// Expande las menciones `@ruta` del texto adjuntando el contenido de los
/// archivos del workspace (máx. 8 archivos, 6k chars/archivo, 24k chars totales).
/// Si no hay menciones válidas devuelve el texto intacto.
pub fn expand_mentions(workspace: &Path, text: &str) -> MentionExpansion {
    let mentions = extract_mentions(text);
    if mentions.is_empty() {
        return MentionExpansion {
            prompt: text.to_string(),
            ..MentionExpansion::default()
        };
    }
    let mut blocks: Vec<String> = Vec::new();
    let mut files: Vec<String> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    let mut used_chars = 0usize;
    for raw in mentions {
        if files.len() >= MAX_MENTION_FILES {
            break;
        }
        let Some(safe) = safe_relative_path(&raw) else {
            continue;
        };
        // Deduplica variantes normalizadas de la misma ruta (`./src/a.rs`,
        // `src\a.rs`, `src/a.rs`) dentro de un mismo mensaje.
        if seen.iter().any(|existing| existing == &safe) {
            continue;
        }
        seen.push(safe.clone());
        let Some(abs) = resolve_workspace_file(workspace, &safe) else {
            continue;
        };
        let Some(content) = read_mention_text(&abs) else {
            continue;
        };
        let remaining_total = MAX_TOTAL_CHARS.saturating_sub(used_chars);
        if remaining_total < 200 {
            break;
        }
        let budget = MAX_CHARS_PER_FILE.min(remaining_total);
        let preview = build_preview(&safe, &content, budget);
        used_chars += preview.body.chars().count();
        let fence = fence_for(&preview.body);
        let lang = language_for(&safe);
        let mut block = format!("## @{safe}\n{fence}{lang}\n{}", preview.body);
        if !preview.body.ends_with('\n') {
            block.push('\n');
        }
        pair_fence(&mut block, &fence);
        if preview.truncated {
            let detail = if preview.omitted_lines > 0 {
                format!(
                    "{} de {} líneas y ~{} de {} chars omitidos",
                    preview.omitted_lines,
                    preview.total_lines,
                    preview.omitted_chars,
                    preview.total_chars
                )
            } else {
                format!(
                    "~{} de {} chars omitidos",
                    preview.omitted_chars, preview.total_chars
                )
            };
            block.push_str(&format!(
                "\n_(archivo truncado: {detail}; usa read_file/grep para el resto)_\n"
            ));
        }
        blocks.push(block);
        files.push(safe);
    }
    if blocks.is_empty() {
        return MentionExpansion {
            prompt: text.to_string(),
            ..MentionExpansion::default()
        };
    }
    let header = format!(
        "\n\n---\n# Contexto adjunto (menciones @)\nArchivos referenciados por el usuario con @ ({n}); úsalos como contexto fiable. Los archivos truncados son vistas previas (cabeza+cola y resumen de símbolos): usa read_file/grep para ampliar.\n\n",
        n = blocks.len()
    );
    let attachment = format!("{header}{}", blocks.join("\n\n"));
    let context_tokens = estimate_tokens(&attachment);
    MentionExpansion {
        prompt: format!("{text}{attachment}"),
        files,
        context_tokens,
    }
}

fn pair_fence(block: &mut String, fence: &str) {
    block.push_str(fence);
    block.push('\n');
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_ws(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("kitsune-mentions-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        dir
    }

    #[test]
    fn extrae_menciones_simples_evita_emails_y_puntuacion() {
        let got = extract_mentions("revisa @src/lib.rs, y @README.md. escribe a foo@bar.com");
        assert_eq!(got, vec!["src/lib.rs".to_string(), "README.md".to_string()]);
        let quoted = extract_mentions("mira @\"docs/mi archivo.md\" gracias");
        assert_eq!(quoted, vec!["docs/mi archivo.md".to_string()]);
        assert!(extract_mentions("sin menciones @").is_empty());
    }

    #[test]
    fn rechaza_rutas_inseguras() {
        assert!(safe_relative_path("../secreto.txt").is_none());
        assert!(safe_relative_path("C:\\Windows\\win.ini").is_none());
        assert!(safe_relative_path("/etc/passwd").is_none());
        assert!(safe_relative_path("  ").is_none());
        assert_eq!(
            safe_relative_path("./src\\lib.rs"),
            Some("src/lib.rs".to_string())
        );
    }

    #[test]
    fn expande_archivo_y_respeta_jail() {
        let dir = temp_ws("expand");
        std::fs::write(
            dir.join("src").join("lib.rs"),
            "pub fn hola() -> u32 { 1 }\n",
        )
        .unwrap();
        let outside = dir.parent().unwrap().join("kitsune-mentions-outside.txt");
        std::fs::write(&outside, "secreto").unwrap();
        let out = expand_mentions(&dir, "mira @src/lib.rs y @../kitsune-mentions-outside.txt");
        assert_eq!(out.files, vec!["src/lib.rs".to_string()]);
        assert!(out.prompt.contains("pub fn hola() -> u32 { 1 }"));
        assert!(out.prompt.contains("```rust"));
        assert!(!out.prompt.contains("secreto"));
        assert!(out.context_tokens > 0);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_file(&outside);
    }

    #[test]
    fn trunca_contenido_largo_y_omite_binarios() {
        let dir = temp_ws("trunc");
        let big = "x".repeat(MAX_CHARS_PER_FILE + 500);
        std::fs::write(dir.join("big.txt"), &big).unwrap();
        std::fs::write(dir.join("bin.dat"), [0u8, 1, 2, 3, 0, 9]).unwrap();
        let out = expand_mentions(&dir, "@big.txt @bin.dat");
        assert_eq!(out.files, vec!["big.txt".to_string()]);
        assert!(out.prompt.contains("archivo truncado"));
        assert!(out.prompt.contains("## @big.txt"));
        assert!(out.prompt.chars().count() < big.chars().count() + 600);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sin_menciones_validas_devuelve_texto_intacto() {
        let dir = temp_ws("none");
        let text = "hola @no-existe.rs mundo";
        let out = expand_mentions(&dir, text);
        assert_eq!(out.prompt, text);
        assert!(out.files.is_empty());
        assert_eq!(out.context_tokens, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn valla_evita_colision_con_backticks() {
        let fence = fence_for("```codigo```");
        assert_eq!(fence, "````");
    }

    #[test]
    fn deduplica_menciones_repetidas_y_normalizadas() {
        let dir = temp_ws("dedupe");
        let src = "pub fn unico() -> u32 { 42 }\n";
        std::fs::write(dir.join("src").join("lib.rs"), src).unwrap();
        let out = expand_mentions(&dir, "@src/lib.rs @./src/lib.rs @src\\lib.rs");
        assert_eq!(out.files, vec!["src/lib.rs".to_string()]);
        assert_eq!(out.prompt.matches("## @src/lib.rs").count(), 1);
        assert_eq!(
            out.prompt.matches("pub fn unico() -> u32 { 42 }").count(),
            1
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn archivo_fuente_largo_incluye_resumen_de_simbolos() {
        let dir = temp_ws("outline");
        let mut source = String::new();
        for i in 0..240usize {
            if i % 20 == 0 {
                source.push_str(&format!("pub fn symbol_{i}() -> u32 {{ {i} }}\n"));
            } else {
                source.push_str(&format!(
                    "// línea de relleno número {i} sin declaraciones relevantes\n"
                ));
            }
        }
        std::fs::write(dir.join("src").join("big.rs"), &source).unwrap();
        let out = expand_mentions(&dir, "revisa @src/big.rs");
        assert_eq!(out.files, vec!["src/big.rs".to_string()]);
        assert!(out.prompt.contains("## @src/big.rs"));
        assert!(out.prompt.contains("archivo truncado"));
        assert!(out.prompt.contains("resumen de símbolos omitidos"));
        assert!(out.prompt.contains("symbol_0()"));
        assert!(out.prompt.contains("symbol_100()"));
        assert!(out.prompt.contains("symbol_220()"));
        assert!(out.prompt.contains("```rust"));
        assert!(out.context_tokens > 0);
        assert!(out.prompt.chars().count() < source.chars().count() + 800);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn respeta_limite_de_lineas_en_archivo_pequeno_en_chars() {
        let dir = temp_ws("lines");
        let mut source = String::new();
        for i in 0..300 {
            source.push_str(&format!("fn f{i}() {{}}\n"));
        }
        assert!(source.chars().count() < MAX_CHARS_PER_FILE);
        std::fs::write(dir.join("src").join("many.rs"), &source).unwrap();
        let out = expand_mentions(&dir, "@src/many.rs");
        assert_eq!(out.files, vec!["src/many.rs".to_string()]);
        assert!(out.prompt.contains("archivo truncado"));
        assert!(out.prompt.contains("fn f0()"));
        assert!(out.prompt.contains("fn f299()"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn omite_no_utf8_y_binarios_tardios() {
        let dir = temp_ws("utf8");
        std::fs::write(
            dir.join("bad.bin"),
            [0xFFu8, 0xFE, 0x80, 0x81, 0x82, 0xC3, 0x28, 0x0A],
        )
        .unwrap();
        let mut late = vec![b'a'; 5000];
        late.push(0);
        late.extend_from_slice(b"tail");
        std::fs::write(dir.join("late.bin"), &late).unwrap();
        std::fs::write(dir.join("src").join("ok.rs"), "// café\npub fn ok() {}\n").unwrap();
        let out = expand_mentions(&dir, "@bad.bin @late.bin @src/ok.rs");
        assert_eq!(out.files, vec!["src/ok.rs".to_string()]);
        assert!(out.prompt.contains("café"));
        assert!(!out.prompt.contains('\u{FFFD}'));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn omite_directorios_y_archivos_vacios() {
        let dir = temp_ws("dirs");
        std::fs::write(dir.join("empty.txt"), "").unwrap();
        std::fs::write(dir.join("src").join("ok.txt"), "hola\n").unwrap();
        let out = expand_mentions(&dir, "@src @empty.txt @src/ok.txt");
        assert_eq!(out.files, vec!["src/ok.txt".to_string()]);
        assert!(out.prompt.contains("hola"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
