//! Plugins declarativos de Kitsune V2: `.kitsune/plugins/<dir>/plugin.json`.
//!
//! Un plugin puede aportar comandos `/` (Markdown), skills y servidores MCP.
//! Si `commands` o `skills` se omiten, se autodetectan `commands/*.md` y
//! `skills/**`. Las rutas declaradas deben ser relativas y permanecer dentro de
//! la carpeta del plugin (se rechazan rutas absolutas, `..` y escapes por
//! enlaces simbólicos).

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::agent::mcp::McpServerConfig;

const MAX_SKILL_DEPTH: usize = 4;

/// Firma barata de un archivo para invalidar cachés de contenido sin leerlo.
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

type CachedManifest = (Option<FileStamp>, Result<PluginManifest, String>);
type ManifestCache = HashMap<PathBuf, CachedManifest>;
type CachedDisabled = (Option<FileStamp>, Vec<String>);
type DisabledCache = HashMap<PathBuf, CachedDisabled>;

fn manifest_cache() -> &'static Mutex<ManifestCache> {
    static CACHE: OnceLock<Mutex<ManifestCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn preferences_cache() -> &'static Mutex<DisabledCache> {
    static CACHE: OnceLock<Mutex<DisabledCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn default_true() -> bool {
    true
}

/// Contenido de `plugin.json`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PluginManifest {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub commands: Vec<String>,
    #[serde(default)]
    pub skills: Vec<String>,
    #[serde(default)]
    pub mcp: Vec<McpServerConfig>,
}

/// Resumen de un plugin para la UI (Ajustes → Extensiones).
#[derive(Clone, Debug)]
pub struct PluginInfo {
    pub name: String,
    pub version: String,
    pub description: String,
    pub enabled: bool,
    pub commands: usize,
    pub skills: usize,
    pub mcp_servers: usize,
    pub errors: Vec<String>,
}

fn plugins_root(workspace: &Path) -> PathBuf {
    workspace.join(".kitsune").join("plugins")
}

fn is_markdown(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.eq_ignore_ascii_case("md"))
        .unwrap_or(false)
}

/// Carpetas de plugins (orden alfabético por nombre de carpeta).
fn plugin_dirs(workspace: &Path) -> Vec<(String, PathBuf)> {
    let root = plugins_root(workspace);
    let Ok(entries) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut dirs: Vec<(String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() || file_type.is_symlink() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        dirs.push((name, entry.path()));
    }
    dirs.sort_by(|a, b| a.0.cmp(&b.0));
    dirs
}

fn read_manifest(dir: &Path) -> Result<PluginManifest, String> {
    let manifest_path = dir.join("plugin.json");
    let stamp = file_stamp(&manifest_path);
    {
        let cache = manifest_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some((cached_stamp, cached)) = cache.get(&manifest_path)
            && *cached_stamp == stamp
        {
            return cached.clone();
        }
    }
    let result: Result<PluginManifest, String> = (|| {
        let raw = std::fs::read_to_string(&manifest_path)
            .map_err(|e| format!("no se pudo leer {}: {e}", manifest_path.display()))?;
        let manifest: PluginManifest =
            serde_json::from_str(&raw).map_err(|e| format!("plugin.json inválido: {e}"))?;
        Ok(manifest)
    })();
    {
        let mut cache = manifest_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.insert(manifest_path, (stamp, result.clone()));
    }
    result
}

fn display_name(manifest: &PluginManifest, dir_name: &str) -> String {
    let trimmed = manifest.name.trim();
    if trimmed.is_empty() {
        dir_name.to_string()
    } else {
        trimmed.to_string()
    }
}

fn is_disabled(name: &str, disabled_plugins: &[String]) -> bool {
    disabled_plugins
        .iter()
        .any(|disabled| disabled.trim() == name)
}

/// Resuelve una ruta declarada dentro de la carpeta del plugin. Rechaza rutas
/// absolutas, componentes `..` y cualquier escape (incluidos symlinks) fuera
/// de `canon_root`.
fn resolve_inside(plugin_dir: &Path, canon_root: &Path, rel: &str) -> Result<PathBuf, String> {
    let trimmed = rel.trim();
    if trimmed.is_empty() {
        return Err("ruta vacía".to_string());
    }
    let rel_path = Path::new(trimmed);
    if rel_path.is_absolute() {
        return Err(format!("ruta absoluta rechazada: {trimmed}"));
    }
    let mut clean = PathBuf::new();
    for component in rel_path.components() {
        match component {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            Component::ParentDir => return Err(format!("ruta con '..' rechazada: {trimmed}")),
            Component::RootDir | Component::Prefix(_) => {
                return Err(format!("ruta absoluta rechazada: {trimmed}"));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(format!("ruta inválida: {trimmed}"));
    }
    let candidate = plugin_dir.join(&clean);
    let canon = std::fs::canonicalize(&candidate)
        .map_err(|e| format!("no se encontró '{trimmed}': {e}"))?;
    if !canon.starts_with(canon_root) {
        return Err(format!("ruta fuera de la carpeta del plugin: {trimmed}"));
    }
    Ok(canon)
}

/// Comandos autodetectados: `commands/*.md` (no recursivo).
fn autodetect_command_files(plugin_dir: &Path) -> Vec<PathBuf> {
    let dir = plugin_dir.join("commands");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = Vec::new();
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_file() || file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        if is_markdown(&path) {
            files.push(path);
        }
    }
    files.sort();
    files
}

/// Recorre `dir` hasta `MAX_SKILL_DEPTH` niveles acumulando `.md` (incluye
/// `SKILL.md`). Ignora symlinks y carpetas `archive`, `node_modules`, `target`
/// y `.git`.
fn collect_markdown(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > MAX_SKILL_DEPTH {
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
        if is_dir {
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if matches!(
                name.to_ascii_lowercase().as_str(),
                "archive" | "node_modules" | "target" | ".git"
            ) {
                continue;
            }
            if depth < MAX_SKILL_DEPTH {
                collect_markdown(&path, depth + 1, out);
            }
        } else if is_markdown(&path) {
            out.push(path);
        }
    }
}

/// Normaliza a rutas canónicas, descarta lo que caiga fuera de `canon_root` y
/// ordena sin duplicados.
fn finalize_plugin_files(files: Vec<PathBuf>, canon_root: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = files
        .into_iter()
        .filter_map(|path| std::fs::canonicalize(&path).ok())
        .filter(|path| path.starts_with(canon_root))
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Archivos de comando de un plugin: declarados en `commands` (validando que
/// sean rutas relativas dentro del plugin) o autodetectados en `commands/*.md`.
fn resolve_command_files(
    plugin_dir: &Path,
    canon_root: &Path,
    declared: &[String],
    errors: &mut Vec<String>,
) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = Vec::new();
    if declared.is_empty() {
        files.extend(autodetect_command_files(plugin_dir));
    } else {
        for rel in declared {
            match resolve_inside(plugin_dir, canon_root, rel) {
                Ok(path) => {
                    if path.is_dir() {
                        let Ok(entries) = std::fs::read_dir(&path) else {
                            errors.push(format!("comando '{rel}': no se pudo leer la carpeta"));
                            continue;
                        };
                        let mut found: Vec<PathBuf> = entries
                            .flatten()
                            .filter(|entry| {
                                entry
                                    .file_type()
                                    .map(|file_type| file_type.is_file() && !file_type.is_symlink())
                                    .unwrap_or(false)
                            })
                            .map(|entry| entry.path())
                            .filter(|path| is_markdown(path))
                            .collect();
                        found.sort();
                        if found.is_empty() {
                            errors
                                .push(format!("comando '{rel}': la carpeta no tiene archivos .md"));
                        }
                        files.extend(found);
                    } else if path.is_file() {
                        if is_markdown(&path) {
                            files.push(path);
                        } else {
                            errors.push(format!("comando '{rel}': no es un archivo .md"));
                        }
                    } else {
                        errors.push(format!("comando '{rel}': no es un archivo ni una carpeta"));
                    }
                }
                Err(error) => errors.push(format!("comando '{rel}': {error}")),
            }
        }
    }
    finalize_plugin_files(files, canon_root)
}

/// Archivos de skill de un plugin: declarados en `skills` (archivo o carpeta,
/// recorriendo hasta profundidad 4) o autodetectados en `skills/**`.
fn resolve_skill_files(
    plugin_dir: &Path,
    canon_root: &Path,
    declared: &[String],
    errors: &mut Vec<String>,
) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = Vec::new();
    if declared.is_empty() {
        let skills_dir = plugin_dir.join("skills");
        if skills_dir.is_dir()
            && let Ok(canon) = std::fs::canonicalize(&skills_dir)
            && canon.starts_with(canon_root)
        {
            collect_markdown(&canon, 1, &mut files);
        }
    } else {
        for rel in declared {
            match resolve_inside(plugin_dir, canon_root, rel) {
                Ok(path) => {
                    if path.is_dir() {
                        let mut found: Vec<PathBuf> = Vec::new();
                        collect_markdown(&path, 1, &mut found);
                        if found.is_empty() {
                            errors.push(format!("skill '{rel}': la carpeta no tiene archivos .md"));
                        }
                        files.extend(found);
                    } else if path.is_file() {
                        if is_markdown(&path) {
                            files.push(path);
                        } else {
                            errors.push(format!("skill '{rel}': no es un archivo .md"));
                        }
                    } else {
                        errors.push(format!("skill '{rel}': no es un archivo ni una carpeta"));
                    }
                }
                Err(error) => errors.push(format!("skill '{rel}': {error}")),
            }
        }
    }
    finalize_plugin_files(files, canon_root)
}

/// Plugins habilitados (manifest válido, `enabled` y fuera de `disabled_plugins`)
/// ordenados alfabéticamente por nombre.
fn active_plugins(
    workspace: &Path,
    disabled_plugins: &[String],
) -> Vec<(String, PathBuf, PluginManifest)> {
    let mut out: Vec<(String, PathBuf, PluginManifest)> = Vec::new();
    for (dir_name, dir) in plugin_dirs(workspace) {
        let Ok(mut manifest) = read_manifest(&dir) else {
            continue;
        };
        let name = display_name(&manifest, &dir_name);
        manifest.name = name.clone();
        if !manifest.enabled || is_disabled(name.as_str(), disabled_plugins) {
            continue;
        }
        out.push((dir_name, dir, manifest));
    }
    out.sort_by(|a, b| {
        a.2.name
            .to_lowercase()
            .cmp(&b.2.name.to_lowercase())
            .then_with(|| a.2.name.cmp(&b.2.name))
            .then_with(|| a.0.cmp(&b.0))
    });
    out
}

/// Descubre todos los plugins de `.kitsune/plugins/*/plugin.json`. Un plugin
/// inválido se devuelve con `enabled = false` y su error en `errors` para que
/// la UI pueda mostrarlo sin romper el resto.
pub fn discover(workspace: &Path, disabled_plugins: &[String]) -> Vec<PluginInfo> {
    let mut infos: Vec<PluginInfo> = Vec::new();
    for (dir_name, dir) in plugin_dirs(workspace) {
        let manifest = match read_manifest(&dir) {
            Ok(manifest) => manifest,
            Err(error) => {
                infos.push(PluginInfo {
                    name: dir_name,
                    version: String::new(),
                    description: String::new(),
                    enabled: false,
                    commands: 0,
                    skills: 0,
                    mcp_servers: 0,
                    errors: vec![error],
                });
                continue;
            }
        };
        let name = display_name(&manifest, &dir_name);
        let enabled = manifest.enabled && !is_disabled(&name, disabled_plugins);
        let mut errors: Vec<String> = Vec::new();
        let (commands, skills) = match std::fs::canonicalize(&dir) {
            Ok(canon_root) => {
                let command_files =
                    resolve_command_files(&dir, &canon_root, &manifest.commands, &mut errors);
                let skill_files =
                    resolve_skill_files(&dir, &canon_root, &manifest.skills, &mut errors);
                (command_files.len(), skill_files.len())
            }
            Err(error) => {
                errors.push(format!(
                    "no se pudo resolver la carpeta del plugin: {error}"
                ));
                (0, 0)
            }
        };
        let mcp_servers = manifest
            .mcp
            .iter()
            .filter(|server| !server.name.trim().is_empty() && !server.command.trim().is_empty())
            .count();
        infos.push(PluginInfo {
            name,
            version: manifest.version,
            description: manifest.description,
            enabled,
            commands,
            skills,
            mcp_servers,
            errors,
        });
    }
    infos.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.name.cmp(&b.name))
    });
    infos
}

/// Manifests de plugins habilitados como `(carpeta, manifest)`. El nombre del
/// manifest siempre queda relleno (cae al nombre de la carpeta si faltaba).
pub fn load_manifests(
    workspace: &Path,
    disabled_plugins: &[String],
) -> Vec<(String, PluginManifest)> {
    active_plugins(workspace, disabled_plugins)
        .into_iter()
        .map(|(dir_name, _dir, manifest)| (dir_name, manifest))
        .collect()
}

/// Plugins deshabilitados según `state_dir/preferences.json` (vacío si no existe).
pub fn disabled_plugins_from_state(state_dir: &Path) -> Vec<String> {
    let path = crate::preferences_store::preferences_path(state_dir);
    let stamp = file_stamp(&path);
    {
        let cache = preferences_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some((cached_stamp, cached)) = cache.get(&path)
            && *cached_stamp == stamp
        {
            return cached.clone();
        }
    }
    let disabled = crate::preferences_store::load_preferences(&path)
        .map(|prefs| prefs.disabled_plugins)
        .unwrap_or_default();
    {
        let mut cache = preferences_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.insert(path, (stamp, disabled.clone()));
    }
    disabled
}

/// Archivos de comando de plugins habilitados como
/// `(ruta, "plugin:<name>", nombre_sugerido_por_stem)`. El orden es alfabético
/// por nombre de plugin y por ruta dentro de cada plugin.
pub fn plugin_command_files(
    workspace: &Path,
    disabled_plugins: &[String],
) -> Vec<(PathBuf, String, String)> {
    let mut out: Vec<(PathBuf, String, String)> = Vec::new();
    for (_dir_name, dir, manifest) in active_plugins(workspace, disabled_plugins) {
        let Ok(canon_root) = std::fs::canonicalize(&dir) else {
            continue;
        };
        let mut errors: Vec<String> = Vec::new();
        let files = resolve_command_files(&dir, &canon_root, &manifest.commands, &mut errors);
        let source = format!("plugin:{}", manifest.name);
        for path in files {
            let Some(stem) = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .map(|stem| stem.trim().to_string())
                .filter(|stem| !stem.is_empty())
            else {
                continue;
            };
            out.push((path, source.clone(), stem));
        }
    }
    out
}

/// Archivos de skill de plugins habilitados (orden alfabético por plugin).
pub fn plugin_skill_files(workspace: &Path, disabled_plugins: &[String]) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for (_dir_name, dir, manifest) in active_plugins(workspace, disabled_plugins) {
        let Ok(canon_root) = std::fs::canonicalize(&dir) else {
            continue;
        };
        let mut errors: Vec<String> = Vec::new();
        for path in resolve_skill_files(&dir, &canon_root, &manifest.skills, &mut errors) {
            if !out.contains(&path) {
                out.push(path);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kitsune-plugins-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_file(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, content).unwrap();
    }

    #[test]
    fn discover_valido_invalido_y_deshabilitado() {
        let workspace = temp_dir("discover");
        let plugins = workspace.join(".kitsune").join("plugins");

        // Plugin válido con comandos/skills/mcp declarados.
        let bueno = plugins.join("revision");
        write_file(
            &bueno.join("plugin.json"),
            r#"{
                "name": "revision-equipo",
                "version": "0.1.0",
                "description": "Revisión de PRs",
                "commands": ["commands/revisar.md"],
                "skills": ["skills"],
                "mcp": [
                    {"name": "docs", "command": "docs-mcp", "args": ["--stdio"]},
                    {"name": "", "command": "ignorado"}
                ]
            }"#,
        );
        write_file(
            &bueno.join("commands").join("revisar.md"),
            "Revisa $ARGUMENTS",
        );
        write_file(&bueno.join("commands").join("no-declarado.md"), "No");
        write_file(
            &bueno.join("skills").join("equipo").join("SKILL.md"),
            "---\nname: equipo\ndescription: d\n---\nCuerpo\n",
        );
        write_file(
            &bueno.join("skills").join("equipo").join("notas.md"),
            "notas",
        );

        // Plugin autodetectado (sin commands/skills/mcp declarados).
        let auto = plugins.join("auto");
        write_file(&auto.join("plugin.json"), r#"{"version":"1.0.0"}"#);
        write_file(&auto.join("commands").join("uno.md"), "uno");
        write_file(&auto.join("commands").join("dos.md"), "dos");
        write_file(&auto.join("skills").join("a").join("SKILL.md"), "skill a");
        write_file(
            &auto.join("skills").join("b").join("c").join("x.md"),
            "skill x",
        );

        // Plugin con JSON inválido: no rompe, queda con error y deshabilitado.
        let roto = plugins.join("roto");
        write_file(&roto.join("plugin.json"), "{ no json");

        // Plugin deshabilitado en su manifest.
        let apagado = plugins.join("apagado");
        write_file(
            &apagado.join("plugin.json"),
            r#"{"name":"apagado","enabled":false,"commands":["commands/c.md"]}"#,
        );
        write_file(&apagado.join("commands").join("c.md"), "c");

        // Plugin habilitado en manifest pero vetado desde preferencias.
        let vetado = plugins.join("vetado");
        write_file(
            &vetado.join("plugin.json"),
            r#"{"name":"vetado","enabled":true,"skills":["skills/s/SKILL.md"]}"#,
        );
        write_file(&vetado.join("skills").join("s").join("SKILL.md"), "s");

        // Declaraciones peligrosas: se rechazan y quedan como error.
        let peligro = plugins.join("peligro");
        write_file(
            &peligro.join("plugin.json"),
            r#"{"name":"peligro","commands":["../fuera.md","/absoluto.md"]}"#,
        );
        write_file(&plugins.join("fuera.md"), "fuera");

        let disabled = vec!["vetado".to_string()];
        let infos = discover(&workspace, &disabled);
        let names: Vec<&str> = infos.iter().map(|info| info.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "apagado",
                "auto",
                "peligro",
                "revision-equipo",
                "roto",
                "vetado"
            ]
        );

        let revision = infos
            .iter()
            .find(|info| info.name == "revision-equipo")
            .unwrap();
        assert!(revision.enabled);
        assert_eq!(revision.version, "0.1.0");
        assert_eq!(revision.description, "Revisión de PRs");
        assert_eq!(revision.commands, 1);
        assert_eq!(revision.skills, 2);
        assert_eq!(revision.mcp_servers, 1);
        assert!(revision.errors.is_empty(), "errores: {:?}", revision.errors);

        let auto = infos.iter().find(|info| info.name == "auto").unwrap();
        assert_eq!(auto.name, "auto", "sin name cae al nombre de carpeta");
        assert!(auto.enabled);
        assert_eq!(auto.commands, 2);
        assert_eq!(auto.skills, 2);

        let roto = infos.iter().find(|info| info.name == "roto").unwrap();
        assert!(!roto.enabled);
        assert_eq!(roto.commands, 0);
        assert!(!roto.errors.is_empty());

        let apagado = infos.iter().find(|info| info.name == "apagado").unwrap();
        assert!(!apagado.enabled);
        assert_eq!(apagado.commands, 1);

        let vetado = infos.iter().find(|info| info.name == "vetado").unwrap();
        assert!(!vetado.enabled);
        assert_eq!(vetado.skills, 1);

        let peligro = infos.iter().find(|info| info.name == "peligro").unwrap();
        assert!(peligro.enabled);
        assert_eq!(peligro.commands, 0);
        assert_eq!(peligro.errors.len(), 2, "errores: {:?}", peligro.errors);
        assert!(peligro.errors.iter().any(|e| e.contains("'..'")));
        assert!(peligro.errors.iter().any(|e| e.contains("absoluta")));

        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[test]
    fn load_manifests_solo_habilitados_y_con_nombre() {
        let workspace = temp_dir("manifests");
        let plugins = workspace.join(".kitsune").join("plugins");
        write_file(
            &plugins.join("zeta").join("plugin.json"),
            r#"{"name":"Alfa","commands":[]}"#,
        );
        write_file(
            &plugins.join("beta").join("plugin.json"),
            r#"{"enabled":false}"#,
        );
        write_file(&plugins.join("roto").join("plugin.json"), "no json");
        write_file(
            &plugins.join("sin-nombre").join("plugin.json"),
            r#"{"version":"2"}"#,
        );

        let manifests = load_manifests(&workspace, &[]);
        let names: Vec<&str> = manifests
            .iter()
            .map(|(_, manifest)| manifest.name.as_str())
            .collect();
        assert_eq!(names, vec!["Alfa", "sin-nombre"]);
        let sin_nombre = manifests
            .iter()
            .find(|(dir, _)| dir == "sin-nombre")
            .map(|(_, manifest)| manifest)
            .unwrap();
        assert_eq!(sin_nombre.name, "sin-nombre");

        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[test]
    fn plugin_command_files_declarados_autodetectados_y_rutas_seguras() {
        let workspace = temp_dir("commands");
        let plugins = workspace.join(".kitsune").join("plugins");

        write_file(
            &plugins.join("b").join("plugin.json"),
            r#"{"name":"beta","commands":["commands/uno.md","../escape.md"]}"#,
        );
        write_file(&plugins.join("b").join("commands").join("uno.md"), "uno");
        write_file(&plugins.join("b").join("escape.md"), "escape");

        write_file(&plugins.join("a").join("plugin.json"), r#"{"name":"alfa"}"#);
        write_file(&plugins.join("a").join("commands").join("dos.md"), "dos");
        write_file(&plugins.join("a").join("commands").join("tres.md"), "tres");
        write_file(&plugins.join("a").join("commands").join("notas.txt"), "no");

        write_file(
            &plugins.join("c").join("plugin.json"),
            r#"{"name":"gamma","commands":["commands/c.md"]}"#,
        );
        write_file(&plugins.join("c").join("commands").join("c.md"), "c");

        // El plugin "c" está deshabilitado.
        let files = plugin_command_files(&workspace, &["gamma".to_string()]);
        let keys: Vec<String> = files
            .iter()
            .map(|(path, source, hint)| {
                let file = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                format!("{source}:{file}:{hint}")
            })
            .collect();
        assert_eq!(
            keys,
            vec![
                "plugin:alfa:dos.md:dos",
                "plugin:alfa:tres.md:tres",
                "plugin:beta:uno.md:uno",
            ]
        );
        assert!(
            files
                .iter()
                .all(|(path, _, _)| path.starts_with(std::fs::canonicalize(&plugins).unwrap()))
        );

        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[test]
    fn plugin_skill_files_declarados_autodetectados_y_rutas_seguras() {
        let workspace = temp_dir("skills");
        let plugins = workspace.join(".kitsune").join("plugins");

        // skills declaradas: una carpeta y un archivo suelto.
        write_file(
            &plugins.join("decl").join("plugin.json"),
            r#"{"name":"declarado","skills":["skills","docs/extra.md","../fuera.md","/abs.md"]}"#,
        );
        write_file(
            &plugins
                .join("decl")
                .join("skills")
                .join("uno")
                .join("SKILL.md"),
            "uno",
        );
        write_file(
            &plugins
                .join("decl")
                .join("skills")
                .join("uno")
                .join("sub")
                .join("nota.md"),
            "nota",
        );
        write_file(&plugins.join("decl").join("docs").join("extra.md"), "extra");
        write_file(
            &plugins.join("decl").join("docs").join("ignorado.txt"),
            "no",
        );
        write_file(&plugins.join("decl").join("fuera.md"), "fuera");

        // skills autodetectadas en skills/**.
        write_file(
            &plugins.join("auto").join("plugin.json"),
            r#"{"name":"automatico"}"#,
        );
        write_file(
            &plugins
                .join("auto")
                .join("skills")
                .join("dos")
                .join("SKILL.md"),
            "dos",
        );
        write_file(
            &plugins.join("auto").join("skills").join("suelta.md"),
            "suelta",
        );

        // El plugin "apagado" no aporta nada.
        write_file(
            &plugins.join("apagado").join("plugin.json"),
            r#"{"name":"apagado","enabled":false}"#,
        );
        write_file(
            &plugins
                .join("apagado")
                .join("skills")
                .join("x")
                .join("SKILL.md"),
            "x",
        );

        let files = plugin_skill_files(&workspace, &[]);
        let names: Vec<String> = files
            .iter()
            .map(|path| {
                let file = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if file.eq_ignore_ascii_case("SKILL.md") {
                    path.parent()
                        .and_then(|p| p.file_name())
                        .and_then(|n| n.to_str())
                        .unwrap_or("")
                        .to_string()
                } else {
                    path.file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("")
                        .to_string()
                }
            })
            .collect();
        assert!(names.contains(&"dos".to_string()), "nombres: {names:?}");
        assert!(names.contains(&"suelta".to_string()), "nombres: {names:?}");
        assert!(names.contains(&"uno".to_string()), "nombres: {names:?}");
        assert!(names.contains(&"nota".to_string()), "nombres: {names:?}");
        assert!(names.contains(&"extra".to_string()), "nombres: {names:?}");
        assert!(
            !names.contains(&"x".to_string()),
            "plugin apagado: {names:?}"
        );
        assert_eq!(names.len(), 5, "nombres: {names:?}");
        let canon_plugins = std::fs::canonicalize(&plugins).unwrap();
        assert!(files.iter().all(|path| path.starts_with(&canon_plugins)));
        assert!(
            !files
                .iter()
                .any(|path| path.file_name().and_then(|n| n.to_str()) == Some("ignorado.txt"))
        );

        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[test]
    fn disabled_plugins_from_state_lee_preferencias() {
        let state = temp_dir("state");
        assert!(disabled_plugins_from_state(&state).is_empty());
        write_file(
            &state.join("preferences.json"),
            r#"{"disabled_plugins":["uno","dos"]}"#,
        );
        assert_eq!(
            disabled_plugins_from_state(&state),
            vec!["uno".to_string(), "dos".to_string()]
        );
        let _ = std::fs::remove_dir_all(&state);
    }
}
