//! Compresión determinista de salidas de herramientas antes de reinyectarlas al
//! historial. El original nunca se pierde: si hay truncado se guarda un artifact
//! inspeccionable desde la UI.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

#[derive(Clone, Debug)]
pub struct CompressedOutput {
    pub text: String,
    pub raw_bytes: usize,
    pub compressed_bytes: usize,
    pub tokens_before: usize,
    pub tokens_after: usize,
    pub artifact: Option<PathBuf>,
}

impl CompressedOutput {
    pub fn saved_tokens(&self) -> usize {
        self.tokens_before.saturating_sub(self.tokens_after)
    }
}

/// Regex de secuencias CSI; si el motor de regex fallase al compilar (patrón
/// constante, en la práctica imposible) se usa el fallback puro `strip_ansi_manual`.
static ANSI_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]").ok());
/// Regex de líneas de diagnóstico; `None` degrada a "ninguna línea coincide" sin pánico.
static ERROR_LINE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:^|\s)(?:error(?:\[|:|\s|$)|fatal|panic(?:ked)?|failed|failure|exception|traceback|cannot find|could not|not found|warning(?::|\s|$)|warning\[|-->|\d+\s*\||\bE0\d{2,4}\b|\bTS\d{3,}\b|(?:[A-Za-z]:)?[\w./\\-]+\.(?:rs|ts|tsx|js|jsx|py|go|java|c|cpp|h|hpp|cs|rb|php|swift|kt|json|toml|yaml|yml|md|txt|xml|html|css|scss|sql|sh|ps1|bat|cmd|ini|cfg|conf|lock|proto|graphql|vue|svelte|blood):\d+(?::\d+)?)",
    )
    .ok()
});

/// Por debajo de este tamaño las salidas se consideran cortas y no se aplican
/// transformaciones con pérdida (deduplicación, colapso de repeticiones, etc.).
const DEDUP_MIN_BYTES: usize = 1_000;
/// Límite por línea en previews de salidas largas.
const LINE_TRUNCATE_CHARS: usize = 240;
/// Máximo de líneas de error/aviso rescatadas del tramo omitido en un shell.
const ERROR_EXCERPT_MAX_LINES: usize = 20;
/// Presupuesto en caracteres para el extracto de errores de un shell.
const ERROR_EXCERPT_CHAR_BUDGET: usize = 2_400;
/// Límites del preview por líneas en `cap_chars`.
const MAX_HEAD_LINES: usize = 80;
const MAX_TAIL_LINES: usize = 48;
const MAX_PREVIEW_ERROR_LINES: usize = 16;
/// Reserva para marcadores y cabecera del extracto de errores en `cap_chars`.
const PREVIEW_MARKER_RESERVE_CHARS: usize = 220;

/// Estimación rápida de tokens sin tokenizer: ASCII ~4 chars/token, no-ASCII ~1.5.
pub fn estimate_tokens(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    // Fast path: la mayoría de salidas de herramientas son ASCII puro.
    if text.is_ascii() {
        return text.len().div_ceil(4);
    }
    let mut ascii = 0usize;
    let mut other = 0usize;
    for ch in text.chars() {
        if ch.is_ascii() {
            ascii += 1;
        } else {
            other += 1;
        }
    }
    // Equivale a ceil(ascii / 4 + other / 1.5) sin punto flotante.
    let scaled = ascii
        .saturating_mul(3)
        .saturating_add(other.saturating_mul(8));
    (scaled.saturating_add(11)) / 12
}

/// Fallback sin regex: elimina secuencias CSI (`ESC [ ... final @-~`) carácter a
/// carácter conservando el resto del texto intacto.
fn strip_ansi_manual(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            if matches!(chars.peek(), Some('[')) {
                chars.next();
                // Parámetros/intermedios hasta el byte final (@..=~).
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            } else {
                out.push(ch);
            }
        } else {
            out.push(ch);
        }
    }
    out
}

pub fn strip_ansi(input: &str) -> String {
    if !input.contains('\x1b') && !input.contains('\r') {
        return input.to_string();
    }
    let no_ansi = match ANSI_RE.as_ref() {
        Some(re) => re.replace_all(input, "").into_owned(),
        None => strip_ansi_manual(input),
    };
    no_ansi.replace("\r\n", "\n").replace('\r', "\n")
}

fn char_count(s: &str) -> usize {
    if s.is_ascii() {
        s.len()
    } else {
        s.chars().count()
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> (&str, bool) {
    if s.len() <= max_chars {
        return (s, false);
    }
    if s.is_ascii() {
        return (&s[..max_chars], true);
    }
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => (&s[..idx], true),
        None => (s, false),
    }
}

fn is_error_line(line: &str) -> bool {
    ERROR_LINE_RE.as_ref().is_some_and(|re| re.is_match(line))
}

/// Añade `line` truncada a `max_chars` y devuelve cuántos caracteres se
/// escribieron (sin contar el salto de línea). No recorta espacios: el texto
/// de líneas ya normalizado por cada herramienta decide si los elimina.
fn push_truncated_line(out: &mut String, line: &str, max_chars: usize) -> usize {
    let (text, _) = truncate_chars(line, max_chars);
    out.push_str(text);
    out.push('\n');
    char_count(text)
}

/// Colapsa rachas de líneas idénticas (comparando sin espacios en los extremos)
/// y rachas de líneas en blanco. Devuelve `None` si no hay nada que colapsar,
/// para no alterar ni copiar salidas que ya son compactas.
fn collapse_repeated_lines(lines: &[&str]) -> Option<Vec<String>> {
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut changed = false;
    let mut i = 0usize;
    while i < lines.len() {
        let key = lines[i].trim();
        let mut j = i + 1;
        while j < lines.len() && lines[j].trim() == key {
            j += 1;
        }
        let run = j - i;
        if key.is_empty() {
            if run > 1 {
                changed = true;
                out.push(String::new());
            } else {
                out.push(lines[i].to_string());
            }
        } else if run >= 2 {
            let marker = format!("… (repetida {run} veces)");
            let line_chars = char_count(lines[i].trim_end());
            let marker_chars = char_count(&marker);
            // Solo colapsar si el marcador cuesta menos que las líneas repetidas.
            if (run - 1).saturating_mul(line_chars) > marker_chars.saturating_add(1) {
                changed = true;
                out.push(lines[i].to_string());
                out.push(marker);
            } else {
                for line in &lines[i..j] {
                    out.push(line.to_string());
                }
            }
        } else {
            out.push(lines[i].to_string());
        }
        i = j;
    }
    if changed { Some(out) } else { None }
}

/// Extrae líneas de diagnóstico únicas de un tramo omitido respetando el
/// presupuesto de líneas y caracteres. Siempre conserva al menos la primera
/// coincidencia encontrada para no ocultar el primer error.
fn collect_error_excerpt<'a, I>(candidates: I, max_lines: usize, max_chars: usize) -> Vec<String>
where
    I: Iterator<Item = &'a str>,
{
    let mut out: Vec<String> = Vec::new();
    if max_lines == 0 || max_chars == 0 {
        return out;
    }
    let mut seen: HashSet<String> = HashSet::new();
    let mut used_chars = 0usize;
    for line in candidates {
        if out.len() >= max_lines {
            break;
        }
        let trimmed = line.trim_end();
        if trimmed.is_empty() || !is_error_line(trimmed) {
            continue;
        }
        let (text, _) = truncate_chars(trimmed, LINE_TRUNCATE_CHARS);
        if !seen.insert(text.to_string()) {
            continue;
        }
        let cost = char_count(text).saturating_add(1);
        if !out.is_empty() && used_chars.saturating_add(cost) > max_chars {
            break;
        }
        used_chars = used_chars.saturating_add(cost);
        out.push(text.to_string());
    }
    out
}

fn sanitize_artifact_name(call_id: &str) -> String {
    let mut cleaned: String = call_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    if cleaned.is_empty() {
        cleaned = "call".to_string();
    }
    let lower = cleaned.to_ascii_lowercase();
    let reserved = matches!(
        lower.as_str(),
        "con"
            | "prn"
            | "aux"
            | "nul"
            | "com1"
            | "com2"
            | "com3"
            | "com4"
            | "com5"
            | "com6"
            | "com7"
            | "com8"
            | "com9"
            | "lpt1"
            | "lpt2"
            | "lpt3"
            | "lpt4"
            | "lpt5"
            | "lpt6"
            | "lpt7"
            | "lpt8"
            | "lpt9"
    );
    if reserved {
        format!("call_{cleaned}")
    } else {
        cleaned
    }
}

/// Restringe el acceso al artifact (y su directorio) al usuario actual,
/// best-effort: cualquier fallo se ignora para no perder la salida cruda.
/// En tests no se lanza `icacls` (evita consolas parpadeando y bloqueos).
fn restrict_artifact_permissions(path: &Path) {
    if cfg!(test) || std::env::var_os("KITSUNE_SKIP_ACL").is_some() {
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if path.is_dir() { 0o700 } else { 0o600 };
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use std::process::Stdio;
        let Some(user) = std::env::var("USERNAME")
            .ok()
            .map(|u| u.trim().to_string())
            .filter(|u| !u.is_empty())
        else {
            return;
        };
        let grant = format!("{user}:F");
        // CREATE_NO_WINDOW: evita el parpadeo de consola al invocar icacls.
        let _ = std::process::Command::new("icacls")
            .arg(path)
            .args(["/inheritance:r", "/grant:r"])
            .arg(&grant)
            .creation_flags(0x0800_0000)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
    }
}

fn write_artifact(artifact_dir: &Path, call_id: &str, content: &str) -> Option<PathBuf> {
    if std::fs::create_dir_all(artifact_dir).is_err() {
        return None;
    }
    restrict_artifact_permissions(artifact_dir);
    let path = artifact_dir.join(format!("{}.txt", sanitize_artifact_name(call_id)));
    match std::fs::write(&path, content) {
        Ok(()) => {
            restrict_artifact_permissions(&path);
            Some(path)
        }
        Err(_) => None,
    }
}

/// Separa `ruta:línea:texto` buscando el primer `:<dígitos>:`; así las rutas
/// Windows (`C:\repo\src\main.rs:12:...`) se agrupan correctamente.
fn parse_grep_line(line: &str) -> Option<(&str, &str, &str)> {
    let bytes = line.as_bytes();
    let mut idx = 0usize;
    while idx < bytes.len() {
        if bytes[idx] == b':' && idx + 1 < bytes.len() && bytes[idx + 1].is_ascii_digit() {
            let mut end = idx + 1;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
            if end < bytes.len() && bytes[end] == b':' {
                let file = &line[..idx];
                if !file.is_empty() {
                    return Some((file, &line[idx + 1..end], &line[end + 1..]));
                }
            }
            idx = end;
            continue;
        }
        idx += 1;
    }
    None
}

fn compress_grep(raw: &str, max_lines: usize) -> (String, bool) {
    let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut stray: Vec<String> = Vec::new();
    let mut total = 0usize;
    let mut omitted = 0usize;

    for line in raw.lines() {
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            continue;
        }
        if let Some((file, line_no, text)) = parse_grep_line(trimmed) {
            if total >= max_lines {
                omitted += 1;
                continue;
            }
            let entry = groups.entry(file.to_string()).or_default();
            if entry.len() >= 8 {
                omitted += 1;
                continue;
            }
            let (text, _) = truncate_chars(text, 220);
            entry.push(format!("  {line_no}:{text}"));
            total += 1;
        } else if stray.len() < 4 {
            let (text, _) = truncate_chars(trimmed, 220);
            stray.push(text.to_string());
        } else {
            omitted += 1;
        }
    }

    let mut out = String::new();
    for (file, lines) in &groups {
        out.push_str(file);
        out.push('\n');
        for line in lines {
            out.push_str(line);
            out.push('\n');
        }
    }
    for line in &stray {
        out.push_str(line);
        out.push('\n');
    }
    if omitted > 0 {
        out.push_str(&format!(
            "… +{omitted} coincidencias omitidas; refina con path/glob o mayor límite.\n"
        ));
    }
    let truncated = omitted > 0;
    (out, truncated)
}

fn compress_diagnostics(raw: &str, max_lines: usize) -> (String, bool) {
    let mut relevant: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for line in raw.lines() {
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            continue;
        }
        if is_error_line(trimmed) && seen.insert(trimmed.to_string()) {
            let (text, _) = truncate_chars(trimmed, 260);
            relevant.push(text.to_string());
        }
    }
    let mut truncated = false;
    if relevant.is_empty() {
        // Sin errores reconocibles: conservar inicio y cola (contexto + resumen).
        let lines: Vec<&str> = raw.lines().filter(|l| !l.trim().is_empty()).collect();
        if lines.len() > max_lines {
            truncated = true;
            let head = (max_lines / 3).max(2).min(lines.len());
            let tail = max_lines
                .saturating_sub(head)
                .max(1)
                .min(lines.len().saturating_sub(head));
            let omitted = lines.len().saturating_sub(head + tail);
            let mut out = String::new();
            for line in lines.iter().take(head) {
                push_truncated_line(&mut out, line.trim_end(), LINE_TRUNCATE_CHARS);
            }
            out.push_str(&format!("… ({omitted} líneas omitidas) …\n"));
            if tail > 0 {
                for line in lines.iter().skip(lines.len() - tail) {
                    push_truncated_line(&mut out, line.trim_end(), LINE_TRUNCATE_CHARS);
                }
            }
            return (out, truncated);
        }
        let mut out = String::new();
        for line in lines {
            let (text, _) = truncate_chars(line.trim_end(), LINE_TRUNCATE_CHARS);
            out.push_str(text);
            out.push('\n');
        }
        return (out, false);
    }
    if relevant.len() > max_lines {
        truncated = true;
        // Conservar primeros y últimos diagnósticos: los primeros suelen ser la
        // causa raíz y los últimos el resumen del verificador.
        let head = (max_lines * 2 / 3).max(1).min(relevant.len());
        let tail = max_lines
            .saturating_sub(head)
            .min(relevant.len().saturating_sub(head));
        let removed = relevant.len().saturating_sub(head + tail);
        let mut out = String::new();
        for line in relevant.iter().take(head) {
            out.push_str(line);
            out.push('\n');
        }
        out.push_str(&format!(
            "… ({removed} líneas de diagnóstico omitidas; corrige los primeros errores y vuelve a verificar.)\n"
        ));
        if tail > 0 {
            for line in relevant.iter().skip(relevant.len() - tail) {
                out.push_str(line);
                out.push('\n');
            }
        }
        return (out, truncated);
    }
    let mut out = relevant.join("\n");
    out.push('\n');
    (out, truncated)
}

fn compress_shell(raw: &str, max_lines: usize) -> (String, bool) {
    let filtered: Vec<&str> = raw
        .lines()
        .filter(|line| {
            let t = line.trim();
            !t.is_empty()
                && !t.starts_with("Compiling ")
                && !t.starts_with("Checking ")
                && !t.starts_with("Downloading ")
                && !t.starts_with("Downloaded ")
                && !t.starts_with("Updating ")
                && !t.starts_with("Blocking waiting")
                && !t.starts_with("Finished ")
        })
        .collect();
    let mut truncated = false;
    let collapsed = if filtered.len() >= 2 && raw.len() >= DEDUP_MIN_BYTES {
        collapse_repeated_lines(&filtered)
    } else {
        None
    };
    let lines: Vec<String> = match collapsed {
        Some(collapsed_lines) => {
            truncated = true;
            collapsed_lines
        }
        None => filtered.into_iter().map(str::to_string).collect(),
    };
    let mut out = String::new();
    if lines.len() > max_lines {
        truncated = true;
        let head_n = (max_lines / 3).max(2).min(lines.len());
        let max_error_lines = (max_lines / 5).clamp(8, ERROR_EXCERPT_MAX_LINES);
        let tail_n = max_lines
            .saturating_sub(head_n + max_error_lines)
            .max(2)
            .min(lines.len().saturating_sub(head_n));
        let tail_start = lines.len().saturating_sub(tail_n).max(head_n);
        let errors = collect_error_excerpt(
            lines[head_n..tail_start].iter().map(String::as_str),
            max_error_lines,
            ERROR_EXCERPT_CHAR_BUDGET,
        );
        let remaining_omitted = lines.len().saturating_sub(head_n + tail_n + errors.len());
        for line in lines.iter().take(head_n) {
            push_truncated_line(&mut out, line, LINE_TRUNCATE_CHARS);
        }
        if errors.is_empty() {
            out.push_str(&format!("… ({remaining_omitted} líneas omitidas) …\n"));
        } else {
            out.push_str(&format!(
                "… ({remaining_omitted} líneas omitidas; {} errores/avisos relevantes conservados) …\n",
                errors.len()
            ));
            out.push_str("… errores/avisos del tramo omitido:\n");
            for error in &errors {
                out.push_str(error);
                out.push('\n');
            }
        }
        for line in lines.iter().skip(tail_start) {
            push_truncated_line(&mut out, line, LINE_TRUNCATE_CHARS);
        }
    } else {
        for line in &lines {
            push_truncated_line(&mut out, line, LINE_TRUNCATE_CHARS);
        }
    }
    (out, truncated)
}

/// Construye un preview inicio+cola por líneas respetando `max_chars`, con un
/// extracto de errores/avisos del tramo omitido cuando caben en el presupuesto.
fn build_line_preview(lines: &[&str], total_chars: usize, max_chars: usize) -> Option<String> {
    if lines.len() <= 8 || max_chars <= PREVIEW_MARKER_RESERVE_CHARS + 128 {
        return None;
    }
    let usable = max_chars - PREVIEW_MARKER_RESERVE_CHARS;
    let head_budget = usable * 55 / 100;
    let tail_budget = usable * 28 / 100;
    let err_budget = usable.saturating_sub(head_budget + tail_budget);

    let mut head_lines: Vec<&str> = Vec::new();
    let mut head_chars = 0usize;
    for &line in lines {
        if head_lines.len() >= MAX_HEAD_LINES {
            break;
        }
        let (text, _) = truncate_chars(line.trim_end(), LINE_TRUNCATE_CHARS);
        let cost = char_count(text).saturating_add(1);
        if !head_lines.is_empty() && head_chars.saturating_add(cost) > head_budget {
            break;
        }
        head_chars = head_chars.saturating_add(cost);
        head_lines.push(line);
    }
    let head_n = head_lines.len();

    let mut tail_lines: Vec<&str> = Vec::new();
    let mut tail_chars = 0usize;
    for &line in lines.iter().rev() {
        if tail_lines.len() >= MAX_TAIL_LINES || lines.len() - tail_lines.len() <= head_n {
            break;
        }
        let (text, _) = truncate_chars(line.trim_end(), LINE_TRUNCATE_CHARS);
        let cost = char_count(text).saturating_add(1);
        if !tail_lines.is_empty() && tail_chars.saturating_add(cost) > tail_budget {
            break;
        }
        tail_chars = tail_chars.saturating_add(cost);
        tail_lines.push(line);
    }
    tail_lines.reverse();
    let tail_n = tail_lines.len();
    let tail_start = lines.len().saturating_sub(tail_n);

    let mut head_text = String::new();
    let mut displayed_chars = 0usize;
    for &line in &head_lines {
        displayed_chars = displayed_chars.saturating_add(push_truncated_line(
            &mut head_text,
            line.trim_end(),
            LINE_TRUNCATE_CHARS,
        ));
    }
    let mut tail_text = String::new();
    for &line in &tail_lines {
        displayed_chars = displayed_chars.saturating_add(push_truncated_line(
            &mut tail_text,
            line.trim_end(),
            LINE_TRUNCATE_CHARS,
        ));
    }

    if tail_start <= head_n {
        // Todas las líneas quedaron cubiertas entre inicio y cola.
        let mut out = head_text;
        out.push_str(&tail_text);
        return if !out.is_empty() && out.len() <= max_chars {
            Some(out)
        } else {
            None
        };
    }

    let omitted_lines = tail_start - head_n;
    let middle_errors = collect_error_excerpt(
        lines[head_n..tail_start].iter().copied(),
        MAX_PREVIEW_ERROR_LINES,
        err_budget,
    );
    for error in &middle_errors {
        displayed_chars = displayed_chars.saturating_add(char_count(error));
    }
    let omitted_chars = total_chars.saturating_sub(displayed_chars);
    let omitted_rest = omitted_lines.saturating_sub(middle_errors.len());
    let mut out =
        String::with_capacity((head_text.len() + tail_text.len() + 512).min(max_chars.max(512)));
    out.push_str(&head_text);
    if middle_errors.is_empty() {
        out.push_str(&format!(
            "… ({omitted_rest} líneas omitidas; ~{omitted_chars} chars omitidos) …\n"
        ));
    } else {
        out.push_str(&format!(
            "… ({omitted_rest} líneas omitidas; ~{omitted_chars} chars omitidos; {} errores/avisos relevantes) …\n",
            middle_errors.len()
        ));
        out.push_str("… errores/avisos del tramo omitido:\n");
        for error in &middle_errors {
            out.push_str(error);
            out.push('\n');
        }
    }
    out.push_str(&tail_text);
    if out.len() <= max_chars {
        Some(out)
    } else {
        None
    }
}

fn cap_chars(text: &str, max_chars: usize) -> (String, bool) {
    let total_chars = char_count(text);
    if total_chars <= max_chars {
        return (text.to_string(), false);
    }
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() > 8
        && let Some(preview) = build_line_preview(&lines, total_chars, max_chars)
    {
        return (preview, true);
    }
    // Salida con pocas líneas pero enorme (p. ej. JSON en una línea):
    // inicio + cola por caracteres con marcador explícito.
    const MARKER_EST_CHARS: usize = 96;
    let available = max_chars.saturating_sub(MARKER_EST_CHARS);
    if available < 2 {
        let (head, _) = truncate_chars(text, max_chars);
        return (head.to_string(), true);
    }
    let head_chars = available * 2 / 3;
    let tail_chars = available - head_chars;
    let omitted_chars = total_chars.saturating_sub(head_chars + tail_chars);
    let head: String = text.chars().take(head_chars).collect();
    let tail: String = text
        .chars()
        .skip(total_chars.saturating_sub(tail_chars))
        .collect();
    (
        format!("{head}\n… (~{omitted_chars} chars omitidos) …\n{tail}"),
        true,
    )
}

/// Comprime la salida de una herramienta y, si hay truncado, guarda el original
/// completo en `artifact_dir/<call_id>.txt`.
pub fn compress_tool_output(
    tool: &str,
    raw_input: &str,
    is_error: bool,
    artifact_dir: &Path,
    call_id: &str,
) -> CompressedOutput {
    let raw = strip_ansi(raw_input);
    let raw_bytes = raw_input.len();
    let tokens_before = estimate_tokens(&raw);

    let (body, mut truncated) = match tool {
        "blood_grep" => compress_grep(&raw, 60),
        "blood_map" => {
            let (s, t) = cap_chars(&raw, 11_000);
            (s, t)
        }
        "blood_verify" => compress_diagnostics(&raw, 110),
        "blood_run" => {
            let (s, t) = compress_shell(&raw, 90);
            let (s2, t2) = cap_chars(&s, 10_000);
            (s2, t || t2)
        }
        "exec_shell" => {
            let (s, t) = compress_shell(&raw, 100);
            let (s2, t2) = cap_chars(&s, 10_000);
            (s2, t || t2)
        }
        "blood_find" | "blood_json" => {
            let (s, t) = cap_chars(&raw, 7_000);
            (s, t)
        }
        "skill" => {
            // El cuerpo cargado por `skill load` debe llegar completo al modelo
            // (hasta ~16k chars); el resto de salidas de `skill` (índice/errores)
            // también cabe sin recorte en este presupuesto.
            let (s, t) = cap_chars(&raw, 16_000);
            (s, t)
        }
        _ => {
            // No colapsar contenido de archivos ni respuestas del usuario: solo
            // salidas de logs/informes grandes donde las repeticiones son ruido.
            let can_dedup = !matches!(
                tool,
                "read_file" | "edit_file" | "write_file" | "skill" | "question"
            ) && raw.len() >= DEDUP_MIN_BYTES;
            if can_dedup {
                let refs: Vec<&str> = raw.lines().collect();
                if let Some(lines) = collapse_repeated_lines(&refs) {
                    let deduped = lines.join("\n");
                    let (s, _) = cap_chars(&deduped, 12_000);
                    (s, true)
                } else {
                    let (s, t) = cap_chars(&raw, 12_000);
                    (s, t)
                }
            } else {
                let (s, t) = cap_chars(&raw, 12_000);
                (s, t)
            }
        }
    };

    let mut text = body.trim_end().to_string();
    if text.is_empty() {
        text = if is_error {
            "(error sin salida)".to_string()
        } else {
            "(sin salida)".to_string()
        };
    }

    let artifact = if truncated || raw_bytes > 60_000 {
        truncated = true;
        write_artifact(artifact_dir, call_id, raw_input)
    } else {
        None
    };

    if truncated {
        let omitted_bytes = raw_bytes.saturating_sub(text.len());
        let artifact_hint = artifact
            .as_ref()
            .map(|p| format!(" salida completa en {}", p.display()))
            .unwrap_or_default();
        text.push_str(&format!(
            "\n… [truncado: ~{omitted_bytes} bytes omitidos;{artifact_hint}]"
        ));
    }

    let tokens_after = estimate_tokens(&text);
    CompressedOutput {
        compressed_bytes: text.len(),
        text,
        raw_bytes,
        tokens_before,
        tokens_after,
        artifact,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_estimados_razonables() {
        assert_eq!(estimate_tokens(""), 0);
        assert!(estimate_tokens("hola mundo") > 0);
        assert!(estimate_tokens("a".repeat(400).as_str()) >= 100);
    }

    fn test_artifact_dir(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("kitsune-comp-{tag}-{}", std::process::id()))
    }

    #[test]
    fn grep_agrupa_y_limita() {
        let mut raw = String::new();
        for i in 0..200 {
            raw.push_str(&format!(
                "src/file{}.rs:{}:fn test_{}() {{}}\n",
                i % 5,
                i + 1,
                i
            ));
        }
        let dir = test_artifact_dir("grep");
        let _ = std::fs::remove_dir_all(&dir);
        let out = compress_tool_output("blood_grep", &raw, false, &dir, "c1");
        assert!(out.text.contains("src/file0.rs"));
        assert!(out.artifact.is_some());
        assert!(out.tokens_after <= out.tokens_before.max(out.tokens_after));
        assert!(out.text.contains("omitidas"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn diagnosticos_extraen_errores() {
        let raw = "Compiling foo\nChecking bar\nerror[E0425]: cannot find value `x`\n --> src/main.rs:3:5\nwarning: unused\nFinished dev\n";
        let dir = test_artifact_dir("diag");
        let out = compress_tool_output("blood_verify", raw, true, &dir, "c2");
        assert!(out.text.contains("error[E0425]"));
        assert!(out.text.contains("src/main.rs:3:5"));
        assert!(!out.text.contains("Compiling foo"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn trunca_y_escribe_artifact() {
        let dir = std::env::temp_dir().join(format!("kitsune-test-art-{}", std::process::id()));
        let raw = (0..500)
            .map(|i| format!("linea {i} con contenido\n"))
            .collect::<String>();
        let out = compress_tool_output("exec_shell", &raw, false, &dir, "call/1");
        assert!(out.text.contains("[truncado"));
        assert!(out.artifact.is_some());
        let path = out.artifact.as_ref();
        if let Some(path) = path {
            assert!(path.exists());
            assert!(
                std::fs::read_to_string(path)
                    .unwrap_or_default()
                    .contains("linea 499")
            );
        }
        assert!(out.text.contains("[truncado"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn grep_agrupa_rutas_windows_y_cuenta_stray_omitidas() {
        let dir = test_artifact_dir("grep-win");
        let _ = std::fs::remove_dir_all(&dir);
        let raw = "C:\\repo\\src\\main.rs:12:fn main() {\nC:\\repo\\src\\main.rs:13:let x = 1;\nlinea suelta\nlinea suelta 2\nlinea suelta 3\nlinea suelta 4\nlinea suelta 5\n";
        let out = compress_tool_output("blood_grep", raw, false, &dir, "win");
        assert!(out.text.contains("C:\\repo\\src\\main.rs"));
        assert!(out.text.contains("12:fn main()"));
        assert!(
            out.text.contains("omitidas"),
            "las stray sobrantes deben contarse"
        );
        assert!(out.artifact.is_some(), "al truncar debe guardar artefacto");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn strip_ansi_limpia_colores_y_normaliza_saltos() {
        let raw = "\x1b[31merror\x1b[0m: fallo\r\nlinea 2\rlinea 3";
        let cleaned = strip_ansi(raw);
        assert_eq!(cleaned, "error: fallo\nlinea 2\nlinea 3");
        assert!(!cleaned.contains('\x1b'));
        assert!(!cleaned.contains('\r'));
        // Texto sin secuencias queda intacto salvo normalización de saltos.
        assert_eq!(strip_ansi("hola mundo"), "hola mundo");
    }

    #[test]
    fn strip_ansi_manual_equivalente_al_regex() {
        let samples = [
            "\x1b[31merror\x1b[0m: fallo",
            "\x1b[1;32mOK\x1b[0m",
            "sin escapes",
            "pre\x1b[?25lfijo\x1b[2Kpost",
        ];
        for sample in samples {
            assert_eq!(
                strip_ansi_manual(sample),
                strip_ansi(sample),
                "el fallback debe coincidir con el regex para {sample:?}"
            );
        }
    }

    #[test]
    fn skill_load_no_se_trunca_hasta_16k() {
        let dir = test_artifact_dir("skill");
        let _ = std::fs::remove_dir_all(&dir);
        let mut raw = String::new();
        let mut i = 0usize;
        while raw.chars().count() < 12_800 {
            raw.push_str(&format!("linea {i} de la skill con contenido util\n"));
            i += 1;
        }
        assert!(raw.chars().count() > 12_000 && raw.chars().count() <= 16_000);
        let out = compress_tool_output("skill", &raw, false, &dir, "skill-call");
        assert_eq!(
            out.text,
            raw.trim_end(),
            "la skill debe conservarse completa"
        );
        assert!(!out.text.contains("[truncado"));
        assert!(out.artifact.is_none());
        assert_eq!(out.tokens_after, estimate_tokens(out.text.trim_end()));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn nombre_de_artefacto_se_limita_y_evita_reservados() {
        let long = "a".repeat(500);
        let name = sanitize_artifact_name(&long);
        assert_eq!(name.len(), 64);
        assert_eq!(sanitize_artifact_name("NUL"), "call_NUL");
        assert_eq!(sanitize_artifact_name("call/1"), "call_1");
    }

    #[test]
    fn salida_corta_permanece_identica() {
        let dir = test_artifact_dir("small-unchanged");
        let _ = std::fs::remove_dir_all(&dir);
        let raw = "ok\nlinea repetida\nlinea repetida";
        let out = compress_tool_output("exec_shell", raw, false, &dir, "small");
        assert_eq!(out.text, raw, "las salidas cortas no deben transformarse");
        assert!(out.artifact.is_none());
        assert_eq!(out.tokens_before, estimate_tokens(raw));
        assert_eq!(out.tokens_after, estimate_tokens(raw));
        assert_eq!(out.saved_tokens(), 0);

        // `read_file` no debe colapsar líneas repetidas ni líneas en blanco.
        let file_content = "fn main() {}\n\n\nfn main() {}";
        let out_file = compress_tool_output("read_file", file_content, false, &dir, "read");
        assert_eq!(out_file.text, file_content);
        assert!(out_file.artifact.is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn colapsa_lineas_repetidas_en_salidas_largas() {
        let dir = test_artifact_dir("dedup");
        let _ = std::fs::remove_dir_all(&dir);
        let repeated = "ERROR: timeout conectando al servidor de pruebas\n".repeat(300);
        let raw = format!("inicio\n{repeated}fin\n");
        assert!(raw.len() >= DEDUP_MIN_BYTES);
        let out = compress_tool_output("exec_shell", &raw, true, &dir, "dedup");
        assert!(
            out.text.contains("… (repetida 300 veces)"),
            "debe indicar la repetición: {}",
            out.text
        );
        assert!(
            out.text
                .contains("ERROR: timeout conectando al servidor de pruebas")
        );
        assert!(out.text.contains("inicio"));
        assert!(out.text.contains("fin"));
        assert!(
            out.tokens_after < out.tokens_before,
            "debe ahorrar tokens: {} -> {}",
            out.tokens_before,
            out.tokens_after
        );
        assert!(out.saved_tokens() > 0);
        let Some(path) = &out.artifact else {
            panic!("al colapsar líneas debe guardar el original en un artifact");
        };
        assert!(path.exists());
        assert!(out.text.contains(path.display().to_string().as_str()));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn colapsa_rachas_de_lineas_en_blanco() {
        let lines = ["inicio", "", "", "", "fin"];
        let Some(collapsed) = collapse_repeated_lines(&lines) else {
            panic!("debe colapsar líneas en blanco repetidas");
        };
        assert_eq!(
            collapsed,
            vec!["inicio".to_string(), String::new(), "fin".to_string()]
        );
        assert!(
            collapse_repeated_lines(&["a", "b", "c"]).is_none(),
            "sin repeticiones no debe cambiar nada"
        );
    }

    #[test]
    fn shell_head_tail_conserva_error_intermedio() {
        let dir = test_artifact_dir("shell-head-tail");
        let _ = std::fs::remove_dir_all(&dir);
        let mut raw = String::from("linea-inicial-0\n");
        for i in 1..300 {
            if i == 150 {
                raw.push_str("error: fallo unico en la linea 150\n");
            }
            raw.push_str(&format!("salida normal numero {i} con algo de texto\n"));
        }
        raw.push_str("linea-final-300\n");
        let out = compress_tool_output("exec_shell", &raw, true, &dir, "shell-err");
        assert!(out.text.contains("linea-inicial-0"), "{}", out.text);
        assert!(out.text.contains("linea-final-300"), "{}", out.text);
        assert!(
            out.text.contains("fallo unico en la linea 150"),
            "el error del tramo omitido debe conservarse: {}",
            out.text
        );
        assert!(out.text.contains("líneas omitidas"));
        assert!(out.tokens_after < out.tokens_before);
        let Some(path) = &out.artifact else {
            panic!("al truncar debe guardar el original en un artifact");
        };
        assert!(out.text.contains(path.display().to_string().as_str()));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn preview_cap_chars_conserva_errores_y_artefacto() {
        let dir = test_artifact_dir("cap-head-tail");
        let _ = std::fs::remove_dir_all(&dir);
        let mut raw = String::from("src/primero.rs\n");
        for i in 1..250 {
            if i == 120 {
                raw.push_str("error[E0425]: simbolo faltante en src/importante.rs:42:7\n");
            }
            raw.push_str(&format!(
                "src/modulo_{i:03}_con_nombre_largo_para_superar_el_limite.rs\n"
            ));
        }
        raw.push_str("src/ultimo.rs\n");
        let out = compress_tool_output("blood_find", &raw, true, &dir, "head-tail");
        assert!(out.text.contains("src/primero.rs"), "{}", out.text);
        assert!(out.text.contains("src/ultimo.rs"), "{}", out.text);
        assert!(
            out.text.contains("error[E0425]"),
            "el error del tramo omitido debe conservarse: {}",
            out.text
        );
        assert!(out.text.contains("líneas omitidas"));
        assert!(out.tokens_after < out.tokens_before);
        let Some(path) = &out.artifact else {
            panic!("al truncar debe guardar el original en un artifact");
        };
        assert!(path.exists());
        assert!(out.text.contains(path.display().to_string().as_str()));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn patrones_de_error_ampliados() {
        for line in [
            "error: fallo",
            "error[E0425]: cannot find value",
            "could not compile paquete",
            "src/app.ts:42:7 - error TS2345: argumento inválido",
            "warning: unused variable",
            "C:\\repo\\src\\main.rs:12:5",
            "panic at src/lib.rs:9",
        ] {
            assert!(is_error_line(line), "debe detectar: {line}");
        }
        assert!(!is_error_line("Finished dev [unoptimized] target(s)"));
    }
}
