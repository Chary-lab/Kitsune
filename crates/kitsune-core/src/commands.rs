//! Comandos personalizados del usuario: `.kitsune/commands/*.md`.
//!
//! Cada archivo se invoca como `/nombre argumentos` y su plantilla sustituye
//! `$ARGUMENTS` (y `$1`..`$9`) por los argumentos recibidos.

use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomCommand {
    pub name: String,
    pub description: String,
    pub template: String,
    pub source: String,
}

fn parse_frontmatter(raw: &str) -> (Option<String>, String) {
    let normalized = raw.replace("\r\n", "\n");
    let mut lines = normalized.lines();
    let first = lines.next().unwrap_or("");
    if first.trim() != "---" {
        return (None, normalized);
    }
    let mut description = None;
    let mut body_lines = Vec::new();
    let mut in_header = true;
    for line in lines {
        if in_header {
            if line.trim() == "---" {
                in_header = false;
                continue;
            }
            if let Some(value) = line.trim().strip_prefix("description:") {
                description = Some(value.trim().trim_matches('"').to_string());
            }
        } else {
            body_lines.push(line);
        }
    }
    if in_header {
        // No había cierre de frontmatter: se trata todo como cuerpo.
        return (None, normalized);
    }
    (description, body_lines.join("\n"))
}

/// Parsea un comando y deriva su descripción si no trae frontmatter.
pub fn parse_command(name: &str, raw: &str, source: &str) -> CustomCommand {
    let (description, template) = parse_frontmatter(raw);
    let derived = template
        .lines()
        .map(|line| line.trim())
        .find(|line| !line.is_empty())
        .map(|line| line.trim_start_matches('#').trim().to_string())
        .unwrap_or_default();
    CustomCommand {
        name: name.to_string(),
        description: description
            .filter(|text| !text.is_empty())
            .unwrap_or_else(|| derived.chars().take(84).collect()),
        template: template.trim().to_string(),
        source: source.to_string(),
    }
}

fn load_dir(dir: &Path, commands: &mut Vec<CustomCommand>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("md"))
        .collect();
    paths.sort();
    for path in paths {
        let Some(name) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        if commands.iter().any(|command| command.name == name) {
            continue; // el proyecto tiene prioridad sobre el ámbito global
        }
        commands.push(parse_command(name, &raw, &path.display().to_string()));
    }
}

/// Carga los comandos del proyecto y los globales (el proyecto gana en colisión).
pub fn load_commands(root: &Path, global_dir: Option<&Path>) -> Vec<CustomCommand> {
    let mut commands = Vec::new();
    load_dir(&root.join(".kitsune").join("commands"), &mut commands);
    if let Some(global) = global_dir {
        load_dir(global, &mut commands);
    }
    commands.sort_by(|a, b| a.name.cmp(&b.name));
    commands
}

/// Expande `$ARGUMENTS` y `$1`..`$9` en la plantilla.
pub fn expand_template(template: &str, arguments: &str) -> String {
    let args: Vec<&str> = arguments.split_whitespace().collect();
    let mut out = template
        .replace("${ARGUMENTS}", arguments)
        .replace("$ARGUMENTS", arguments);
    for (index, value) in args.iter().enumerate().take(9) {
        let marker = format!("${}", index + 1);
        out = out.replace(&marker, value);
    }
    out
}

/// Busca un comando por nombre (sin `/`).
pub fn find_command(root: &Path, global_dir: Option<&Path>, name: &str) -> Option<CustomCommand> {
    load_commands(root, global_dir)
        .into_iter()
        .find(|command| command.name == name)
}

/// Si `input` empieza por `/nombre`, devuelve el prompt expandido del comando.
/// Los comandos internos de la CLI (`/ayuda`, `/costo`, ...) no se interpretan aquí.
pub fn resolve_invocation(
    root: &Path,
    global_dir: Option<&Path>,
    input: &str,
) -> Option<(String, String)> {
    let trimmed = input.trim();
    let rest = trimmed.strip_prefix('/')?;
    let mut parts = rest.splitn(2, char::is_whitespace);
    let name = parts.next()?.trim();
    if name.is_empty() {
        return None;
    }
    let arguments = parts.next().unwrap_or("").trim();
    let command = find_command(root, global_dir, name)?;
    Some((
        command.name.clone(),
        expand_template(&command.template, arguments),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kitsune-v2-commands-{tag}-{}-{}",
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
    fn frontmatter_expansion_y_carga() {
        let root = temp_dir("root");
        let dir = root.join(".kitsune").join("commands");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("revisar.md"),
            "---\ndescription: Revisa cambios\n---\nRevisa $1 y $2. Contexto: $ARGUMENTS\n",
        )
        .unwrap();
        std::fs::write(dir.join("resumen.md"), "# Resume el repo\n\nSolo resume.\n").unwrap();
        let commands = load_commands(&root, None);
        assert_eq!(commands.len(), 2);
        assert_eq!(commands[0].name, "resumen");
        assert_eq!(commands[0].description, "Resume el repo");
        let revisar = find_command(&root, None, "revisar").unwrap();
        assert_eq!(revisar.description, "Revisa cambios");
        assert_eq!(
            expand_template(&revisar.template, "src/a.rs pruebas"),
            "Revisa src/a.rs y pruebas. Contexto: src/a.rs pruebas"
        );
        let (name, expanded) =
            resolve_invocation(&root, None, "/revisar src/main.rs tests").unwrap();
        assert_eq!(name, "revisar");
        assert!(expanded.starts_with("Revisa src/main.rs y tests."));
        assert!(resolve_invocation(&root, None, "/desconocido x").is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn comando_global_y_prioridad_de_proyecto() {
        let root = temp_dir("proj");
        let global = temp_dir("global");
        std::fs::create_dir_all(root.join(".kitsune/commands")).unwrap();
        std::fs::write(
            root.join(".kitsune/commands/uno.md"),
            "del proyecto $ARGUMENTS",
        )
        .unwrap();
        std::fs::write(global.join("uno.md"), "global").unwrap();
        std::fs::write(global.join("dos.md"), "otro global").unwrap();
        let commands = load_commands(&root, Some(&global));
        assert_eq!(commands.len(), 2);
        let uno = find_command(&root, Some(&global), "uno").unwrap();
        assert!(uno.template.contains("del proyecto"));
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&global);
    }
}
