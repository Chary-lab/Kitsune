//! Comandos personalizados del usuario: `.kitsune/commands/*.md`.
//!
//! Cada archivo se invoca como `/nombre argumentos` y su plantilla sustituye
//! `$ARGUMENTS` (y `$1`..`$9`) por los argumentos recibidos.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomCommand {
    pub name: String,
    pub description: String,
    pub template: String,
    pub source: String,
}

/// Firma barata de un archivo para invalidar la caché de comandos sin leerlo.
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

struct CachedCommand {
    stamp: FileStamp,
    name: String,
    source: String,
    command: CustomCommand,
}

fn command_cache() -> &'static Mutex<HashMap<PathBuf, CachedCommand>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, CachedCommand>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Lee y parsea un archivo de comando cacheando el resultado por
/// `(ruta, nombre, fuente, mtime, len)`.
fn load_command_file(path: &Path, name: &str, source: &str) -> Option<CustomCommand> {
    let Some(stamp) = file_stamp(path) else {
        let mut cache = command_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.remove(path);
        return None;
    };
    {
        let cache = command_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = cache.get(path)
            && entry.stamp == stamp
            && entry.name == name
            && entry.source == source
        {
            return Some(entry.command.clone());
        }
    }
    let Ok(raw) = std::fs::read_to_string(path) else {
        let mut cache = command_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.remove(path);
        return None;
    };
    let command = parse_command(name, &raw, source);
    {
        let mut cache = command_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.insert(
            path.to_path_buf(),
            CachedCommand {
                stamp,
                name: name.to_string(),
                source: source.to_string(),
                command: command.clone(),
            },
        );
    }
    Some(command)
}

pub fn parse_frontmatter(raw: &str) -> (Option<String>, String) {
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
        if commands.iter().any(|command| command.name == name) {
            continue; // el proyecto tiene prioridad sobre el ámbito global
        }
        let source = path.display().to_string();
        if let Some(command) = load_command_file(&path, name, &source) {
            commands.push(command);
        }
    }
}

/// Carga los comandos del proyecto, de los plugins habilitados y los globales.
/// Prioridad ante colisión de nombre: proyecto > plugins (alfabético) > global.
pub fn load_commands(root: &Path, global_dir: Option<&Path>) -> Vec<CustomCommand> {
    let mut commands = Vec::new();
    load_dir(&root.join(".kitsune").join("commands"), &mut commands);

    // `global_dir` es `state_dir/commands`: su padre es el directorio de estado,
    // donde vive `preferences.json` con los plugins deshabilitados.
    let disabled_plugins = global_dir
        .and_then(|global| global.parent())
        .map(crate::plugins::disabled_plugins_from_state)
        .unwrap_or_default();
    for (path, source, name_hint) in crate::plugins::plugin_command_files(root, &disabled_plugins) {
        let name = name_hint.trim();
        if name.is_empty() || commands.iter().any(|command| command.name == name) {
            continue; // el proyecto tiene prioridad sobre los plugins
        }
        if let Some(command) = load_command_file(&path, name, &source) {
            commands.push(command);
        }
    }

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

    #[test]
    fn comandos_de_plugins_habilitados_y_prioridad() {
        let root = temp_dir("plugin-proj");
        let state = temp_dir("plugin-state");
        let global = state.join("commands");
        std::fs::create_dir_all(root.join(".kitsune/commands")).unwrap();
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(root.join(".kitsune/plugins/equipo/commands")).unwrap();
        std::fs::write(
            root.join(".kitsune/plugins/equipo/plugin.json"),
            r#"{"name":"equipo","commands":["commands/revisar-equipo.md","commands/compartido.md"]}"#,
        )
        .unwrap();
        std::fs::write(
            root.join(".kitsune/plugins/equipo/commands/revisar-equipo.md"),
            "---\ndescription: Revisión del equipo\n---\nRevisa $ARGUMENTS con el checklist del equipo.\n",
        )
        .unwrap();
        std::fs::write(
            root.join(".kitsune/plugins/equipo/commands/compartido.md"),
            "versión del plugin",
        )
        .unwrap();
        std::fs::write(
            root.join(".kitsune/commands/compartido.md"),
            "versión del proyecto",
        )
        .unwrap();
        std::fs::write(global.join("compartido.md"), "versión global").unwrap();
        std::fs::write(global.join("solo-global.md"), "global").unwrap();

        let commands = load_commands(&root, Some(&global));
        let names: Vec<&str> = commands.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["compartido", "revisar-equipo", "solo-global"]);
        let equipo = commands
            .iter()
            .find(|c| c.name == "revisar-equipo")
            .unwrap();
        assert_eq!(equipo.description, "Revisión del equipo");
        assert_eq!(equipo.source, "plugin:equipo");
        assert!(equipo.template.contains("$ARGUMENTS"));
        let compartido = commands.iter().find(|c| c.name == "compartido").unwrap();
        assert!(compartido.template.contains("proyecto"));
        let (name, expanded) =
            resolve_invocation(&root, Some(&global), "/revisar-equipo src/").unwrap();
        assert_eq!(name, "revisar-equipo");
        assert!(expanded.contains("src/"));

        // Con preferencias que deshabilitan el plugin, sus comandos desaparecen.
        std::fs::write(
            state.join("preferences.json"),
            r#"{"disabled_plugins":["equipo"]}"#,
        )
        .unwrap();
        let without = load_commands(&root, Some(&global));
        assert!(without.iter().all(|c| c.name != "revisar-equipo"));
        assert!(without.iter().any(|c| c.name == "solo-global"));
        let compartido = without.iter().find(|c| c.name == "compartido").unwrap();
        assert!(compartido.template.contains("proyecto"));

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&state);
    }
}
