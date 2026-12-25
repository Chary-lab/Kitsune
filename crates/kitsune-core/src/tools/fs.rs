//! Herramientas de ficheros propias en Rust: `read`, `write`, `edit`.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::tools::args::{arg_bool, arg_str, arg_u64, truncate_text};
use crate::tools::{sha256_file, ToolError, ToolErrorCode, ToolMeta, ToolOutput};
use crate::ContentBlock;

const READ_MAX_BYTES: usize = 65_536;
const WRITE_MAX_BYTES: usize = 512 * 1024;
const EDIT_MAX_BYTES: usize = 256 * 1024;

pub fn validate_path(root: &Path, raw: &str, must_exist: bool) -> Result<PathBuf, ToolError> {
    let root_canon = std::fs::canonicalize(root).map_err(|error| {
        ToolError::new(
            ToolErrorCode::InvalidArgs,
            format!("workspace inválido {}: {error}", root.display()),
        )
    })?;
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(ToolError::new(ToolErrorCode::InvalidArgs, "ruta vacía"));
    }
    let raw_path = Path::new(raw);
    let candidate = if raw_path.is_absolute() {
        raw_path.to_path_buf()
    } else {
        root_canon.join(raw_path)
    };
    // Comprobación léxica temprana (resuelve `..` y compara sin el prefijo
    // verbatim `\\?\` de Windows): las rutas absolutas escritas por el usuario
    // dentro del workspace deben aceptarse igual que las relativas.
    let normalized = lexical_normalize(&candidate);
    if !path_starts_with(&normalized, &root_canon) {
        return Err(ToolError::new(
            ToolErrorCode::NotAllowed,
            format!("la ruta '{raw}' escapa del workspace"),
        ));
    }
    let checked = if candidate.exists() || must_exist {
        std::fs::canonicalize(&candidate).map_err(|error| {
            ToolError::new(
                ToolErrorCode::NotFound,
                format!("no se pudo resolver {raw}: {error}"),
            )
        })?
    } else {
        let parent = normalized.parent().ok_or_else(|| {
            ToolError::new(ToolErrorCode::InvalidArgs, format!("ruta sin padre: {raw}"))
        })?;
        let parent_canon = std::fs::canonicalize(parent).map_err(|error| {
            ToolError::new(
                ToolErrorCode::NotFound,
                format!("no existe el directorio de {raw}: {error}"),
            )
        })?;
        let name = normalized.file_name().ok_or_else(|| {
            ToolError::new(
                ToolErrorCode::InvalidArgs,
                format!("ruta sin nombre: {raw}"),
            )
        })?;
        parent_canon.join(name)
    };
    if !path_starts_with(&checked, &root_canon) {
        return Err(ToolError::new(
            ToolErrorCode::NotAllowed,
            format!("la ruta '{raw}' escapa del workspace"),
        ));
    }
    Ok(checked)
}

/// Quita el prefijo verbatim `\\?\` de Windows (incluido `\\?\UNC\`).
fn strip_verbatim(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        return PathBuf::from(rest);
    }
    path.to_path_buf()
}

/// ¿`child` está dentro de `base`? Tolera prefijos verbatim y mayúsculas en
/// Windows (las rutas de disco no distinguen mayúsculas).
fn path_starts_with(child: &Path, base: &Path) -> bool {
    #[cfg(windows)]
    {
        let child = strip_verbatim(child)
            .to_string_lossy()
            .replace('/', "\\")
            .to_ascii_lowercase();
        let base = strip_verbatim(base)
            .to_string_lossy()
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_ascii_lowercase();
        child == base || child.starts_with(&format!("{base}\\"))
    }
    #[cfg(not(windows))]
    {
        child.starts_with(base)
    }
}

/// Devuelve la ruta relativa a la raíz si está dentro; si no, la original.
pub fn relative_to(root: &Path, path: &Path) -> String {
    let root_canon = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    match path.strip_prefix(&root_canon) {
        Ok(rel) if rel.as_os_str().is_empty() => ".".to_string(),
        Ok(rel) => rel.to_string_lossy().replace('\\', "/"),
        Err(_) => path.to_string_lossy().to_string(),
    }
}

fn lexical_normalize(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn text_output(text: String, backend: &str, truncated: bool, extra: Value) -> ToolOutput {
    ToolOutput {
        content: vec![ContentBlock::Text { text: text.clone() }],
        is_error: false,
        metadata: ToolMeta {
            backend: backend.to_string(),
            truncated,
            bytes_out: text.len() as u64,
            duration_ms: 0,
            extra,
        },
    }
}

pub fn read(root: &Path, args: &Value) -> Result<ToolOutput, ToolError> {
    let raw = arg_str(args, "path")
        .ok_or_else(|| ToolError::new(ToolErrorCode::InvalidArgs, "falta 'path'"))?;
    let path = validate_path(root, &raw, true)?;
    if !path.is_file() {
        return Err(ToolError::new(
            ToolErrorCode::InvalidArgs,
            format!("no es un archivo: {raw}"),
        ));
    }
    let bytes = std::fs::read(&path).map_err(|error| {
        ToolError::new(
            ToolErrorCode::NotFound,
            format!("no se pudo leer {raw}: {error}"),
        )
    })?;
    if bytes.iter().take(8192).any(|b| *b == 0) {
        return Err(ToolError::new(
            ToolErrorCode::BinaryFile,
            format!("{raw} parece un archivo binario"),
        ));
    }
    let content = String::from_utf8_lossy(&bytes);
    let all_lines: Vec<&str> = content.lines().collect();
    let total = all_lines.len();
    let offset = arg_u64(args, "offset").unwrap_or(1).max(1) as usize;
    let limit = arg_u64(args, "limit").unwrap_or(200).clamp(1, 2000) as usize;
    let start = offset.saturating_sub(1).min(total);
    let end = (start + limit).min(total);
    let mut text = String::new();
    for (index, line) in all_lines[start..end].iter().enumerate() {
        text.push_str(&format!("{:6}\t{}\n", start + index + 1, line));
    }
    if text.is_empty() {
        text.push_str("(archivo vacío o rango fuera de límites)\n");
    }
    let (final_text, truncated) = truncate_text(&text, READ_MAX_BYTES);
    let hash = sha256_file(&path);
    Ok(text_output(
        final_text,
        "rust:fs",
        truncated,
        json!({
            "path": raw, "start_line": start + 1, "end_line": end, "total_lines": total, "sha256": hash
        }),
    ))
}

fn atomic_write(path: &Path, content: &[u8]) -> Result<(), ToolError> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
    let parent = path
        .parent()
        .ok_or_else(|| ToolError::new(ToolErrorCode::InvalidArgs, "ruta sin directorio padre"))?;
    let temp = parent.join(format!(
        ".{}.kitsune-tmp-{}-{}",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("archivo"),
        std::process::id(),
        NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
    ));
    if let Err(error) = std::fs::write(&temp, content) {
        let _ = std::fs::remove_file(&temp);
        return Err(ToolError::new(
            ToolErrorCode::ExecFailed,
            format!("no se pudo escribir temporal: {error}"),
        ));
    }
    if let Err(error) = std::fs::rename(&temp, path) {
        let _ = std::fs::remove_file(&temp);
        return Err(ToolError::new(
            ToolErrorCode::ExecFailed,
            format!("no se pudo reemplazar {}: {error}", path.display()),
        ));
    }
    Ok(())
}

pub fn write(root: &Path, args: &Value) -> Result<ToolOutput, ToolError> {
    let raw = arg_str(args, "path")
        .ok_or_else(|| ToolError::new(ToolErrorCode::InvalidArgs, "falta 'path'"))?;
    let content = arg_str(args, "content")
        .ok_or_else(|| ToolError::new(ToolErrorCode::InvalidArgs, "falta 'content'"))?;
    if content.len() > WRITE_MAX_BYTES {
        return Err(ToolError::new(
            ToolErrorCode::TooLarge,
            "contenido supera 512 KiB",
        ));
    }
    let path = validate_path(root, &raw, false)?;
    if path.is_dir() {
        return Err(ToolError::new(
            ToolErrorCode::InvalidArgs,
            format!("no se puede escribir sobre un directorio: {raw}"),
        ));
    }
    atomic_write(&path, content.as_bytes())?;
    Ok(text_output(
        format!("escrito {} ({} bytes)\n", raw, content.len()),
        "rust:fs",
        false,
        json!({"path": raw, "bytes": content.len()}),
    ))
}

pub fn edit(root: &Path, args: &Value) -> Result<ToolOutput, ToolError> {
    let raw = arg_str(args, "path")
        .ok_or_else(|| ToolError::new(ToolErrorCode::InvalidArgs, "falta 'path'"))?;
    let old = arg_str(args, "old")
        .ok_or_else(|| ToolError::new(ToolErrorCode::InvalidArgs, "falta 'old'"))?;
    let new = arg_str(args, "new")
        .ok_or_else(|| ToolError::new(ToolErrorCode::InvalidArgs, "falta 'new'"))?;
    if old.is_empty() {
        return Err(ToolError::new(
            ToolErrorCode::InvalidArgs,
            "'old' no puede estar vacío",
        ));
    }
    if old.len() + new.len() > EDIT_MAX_BYTES {
        return Err(ToolError::new(
            ToolErrorCode::TooLarge,
            "old+new supera 256 KiB",
        ));
    }
    let replace_all = arg_bool(args, "replace_all").unwrap_or(false);
    let path = validate_path(root, &raw, true)?;
    let content = std::fs::read_to_string(&path).map_err(|error| {
        ToolError::new(
            ToolErrorCode::InvalidArgs,
            format!("no se pudo leer {raw} como UTF-8: {error}"),
        )
    })?;
    let occurrences = content.matches(&old).count();
    if occurrences == 0 {
        return Err(ToolError::new(
            ToolErrorCode::NotFound,
            "'old' no aparece en el archivo",
        ));
    }
    if occurrences > 1 && !replace_all {
        return Err(ToolError::new(
            ToolErrorCode::InvalidArgs,
            format!("'old' aparece {occurrences} veces; usa replace_all o afina el texto"),
        ));
    }
    let updated = if replace_all {
        content.replace(&old, &new)
    } else {
        content.replacen(&old, &new, 1)
    };
    atomic_write(&path, updated.as_bytes())?;
    Ok(text_output(
        format!(
            "editado {raw}: {} reemplazo(s)\n",
            if replace_all { occurrences } else { 1 }
        ),
        "rust:fs",
        false,
        json!({"path": raw, "replacements": if replace_all { occurrences } else { 1 }}),
    ))
}

fn collect_dir(
    dir: &Path,
    root_canon: &Path,
    depth_left: u32,
    show_hidden: bool,
    out: &mut Vec<String>,
    limit: usize,
    truncated: &mut bool,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    paths.sort();
    for path in paths {
        if out.len() >= limit {
            *truncated = true;
            return;
        }
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        if !show_hidden && name.starts_with('.') {
            continue;
        }
        // No listar ni recorrer enlaces/carpetas que salgan del workspace.
        let Ok(real) = std::fs::canonicalize(&path) else {
            continue;
        };
        if !path_starts_with(&real, root_canon) {
            continue;
        }
        let rel = path
            .strip_prefix(root_canon)
            .map(|inner| inner.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| relative_to(root_canon, &path));
        if real.is_dir() {
            out.push(format!("d {rel}/"));
            if depth_left > 1 {
                collect_dir(
                    &path,
                    root_canon,
                    depth_left - 1,
                    show_hidden,
                    out,
                    limit,
                    truncated,
                );
            }
        } else {
            out.push(format!("f {rel}"));
        }
    }
}

/// Lista un directorio del workspace (estilo `list_dir` de DSH).
pub fn list_dir(root: &Path, args: &Value) -> Result<ToolOutput, ToolError> {
    let raw = arg_str(args, "path").unwrap_or_else(|| ".".to_string());
    let path = validate_path(root, &raw, true)?;
    if !path.is_dir() {
        return Err(ToolError::new(
            ToolErrorCode::InvalidArgs,
            format!("no es un directorio: {raw}"),
        ));
    }
    let root_canon = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let depth = arg_u64(args, "depth").unwrap_or(2).clamp(1, 4) as u32;
    let show_hidden = arg_bool(args, "show_hidden").unwrap_or(false);
    let limit = arg_u64(args, "limit").unwrap_or(500).clamp(1, 2000) as usize;
    let mut lines = Vec::new();
    let mut truncated = false;
    collect_dir(
        &path,
        &root_canon,
        depth,
        show_hidden,
        &mut lines,
        limit,
        &mut truncated,
    );
    let text = if lines.is_empty() {
        "(directorio vacío)".to_string()
    } else {
        lines.join("\n")
    };
    Ok(text_output(
        text,
        "rust:fs",
        truncated,
        json!({"path": raw, "depth": depth, "entries": lines.len()}),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kitsune-v2-fs-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn read_write_edit_y_limites() {
        let root = tmp("rw");
        write(
            &root,
            &json!({"path":"notas.txt","content":"uno\ndos\ntres\n"}),
        )
        .unwrap();
        let out = read(&root, &json!({"path":"notas.txt","offset":2,"limit":1})).unwrap();
        assert!(out.plain_text().contains("2\tdos"));
        edit(&root, &json!({"path":"notas.txt","old":"dos","new":"DOS"})).unwrap();
        let out = read(&root, &json!({"path":"notas.txt"})).unwrap();
        assert!(out.plain_text().contains("DOS"));
        let err = edit(&root, &json!({"path":"notas.txt","old":"x","new":"y"})).unwrap_err();
        assert_eq!(err.code, ToolErrorCode::NotFound);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn list_dir_recursivo_y_ocultos() {
        let root = tmp("list");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/main.rs"), "fn main() {}").unwrap();
        std::fs::write(root.join(".oculto"), "x").unwrap();
        let shallow = list_dir(&root, &json!({"path": "."})).unwrap();
        let text = shallow.plain_text();
        assert!(text.contains("d src/"));
        assert!(text.contains("f src/main.rs"));
        assert!(!text.contains(".oculto"));
        let hidden = list_dir(
            &root,
            &json!({"path": ".", "show_hidden": true, "depth": 1}),
        )
        .unwrap();
        assert!(hidden.plain_text().contains(".oculto"));
        assert!(list_dir(&root, &json!({"path": "../"})).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rechaza_escape_del_workspace() {
        let root = tmp("escape");
        let err = read(&root, &json!({"path":"../../Cargo.toml"})).unwrap_err();
        assert_eq!(err.code, ToolErrorCode::NotAllowed);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn acepta_rutas_absolutas_dentro_del_workspace_y_rechaza_fuera() {
        let root = tmp("absolutas");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/nota.txt"), "hola").unwrap();
        let root_canon = std::fs::canonicalize(&root).unwrap();
        // La raíz absoluta (sin prefijo verbatim) debe aceptarse.
        let inside_root = validate_path(&root, &root.to_string_lossy(), true).unwrap();
        assert_eq!(inside_root, root_canon);
        // Archivo absoluto dentro del workspace.
        let inside_file = root_canon.join("sub").join("nota.txt");
        let out = read(&root, &json!({"path": inside_file.to_string_lossy()})).unwrap();
        assert!(out.plain_text().contains("hola"));
        // Archivo nuevo absoluto en subdirectorio existente.
        let new_file = root_canon.join("sub").join("nuevo.txt");
        let validated = validate_path(&root, &new_file.to_string_lossy(), false).unwrap();
        assert!(validated.ends_with("nuevo.txt"));
        // Ruta absoluta fuera del workspace: rechazada.
        let outside = std::env::temp_dir().join("kitsune-v2-fs-absoluta-fuera.txt");
        let err = validate_path(&root, &outside.to_string_lossy(), false).unwrap_err();
        assert_eq!(err.code, ToolErrorCode::NotAllowed);
        // Escape con `..` hacia fuera: rechazado.
        let escape = format!("{}\\..\\..\\Cargo.toml", root_canon.display());
        let err = validate_path(&root, &escape, false).unwrap_err();
        assert_eq!(err.code, ToolErrorCode::NotAllowed);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn write_rechaza_directorios_y_no_deja_temporales() {
        let root = tmp("write-dir");
        let err = write(&root, &json!({"path": ".", "content": "x"})).unwrap_err();
        assert_eq!(err.code, ToolErrorCode::InvalidArgs);
        std::fs::create_dir_all(root.join("sub")).unwrap();
        let err = write(&root, &json!({"path": "sub", "content": "x"})).unwrap_err();
        assert_eq!(err.code, ToolErrorCode::InvalidArgs);
        write(&root, &json!({"path": "sub/ok.txt", "content": "hola"})).unwrap();
        let leftovers: Vec<_> = std::fs::read_dir(root.join("sub"))
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().contains("kitsune-tmp"))
            .collect();
        assert!(leftovers.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn list_dir_marca_truncado_solo_si_sobran_entradas() {
        let root = tmp("limit");
        std::fs::write(root.join("a.txt"), "a").unwrap();
        std::fs::write(root.join("b.txt"), "b").unwrap();
        let exact = list_dir(&root, &json!({"path": ".", "limit": 2})).unwrap();
        assert!(!exact.metadata.truncated);
        std::fs::write(root.join("c.txt"), "c").unwrap();
        let cut = list_dir(&root, &json!({"path": ".", "limit": 2})).unwrap();
        assert!(cut.metadata.truncated);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn list_dir_no_sigue_enlaces_fuera_del_workspace() {
        let root = tmp("symlink-root");
        let outside = tmp("symlink-outside");
        std::fs::write(outside.join("secreto.txt"), "no").unwrap();
        let link = root.join("enlace");
        let created = {
            #[cfg(windows)]
            {
                std::os::windows::fs::symlink_dir(&outside, &link).is_ok()
            }
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&outside, &link).is_ok()
            }
            #[cfg(not(any(windows, unix)))]
            {
                let _ = (&outside, &link);
                false
            }
        };
        if created {
            std::fs::write(root.join("normal.txt"), "ok").unwrap();
            let out = list_dir(
                &root,
                &json!({"path": ".", "show_hidden": true, "depth": 4}),
            )
            .unwrap();
            let text = out.plain_text();
            assert!(text.contains("normal.txt"));
            assert!(!text.contains("secreto.txt"));
            assert!(!text.contains("enlace"));
        }
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
    }
}
