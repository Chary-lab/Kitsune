#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! Kitsune — Agent Harness nativo con GPUI + Glassmorphism + Blood.
//!
//! Arranque: ventana blurred sin barra nativa (barra custom arrastrable), tema oscuro
//! translúcido, motor Tokio en segundo plano y canal async hacia la UI.

mod agent;
mod ai;
mod app;
mod blood;
mod custom_commands;
mod diff_util;
mod flywheel;
mod folder_picker;
mod memory;
mod plugins;
mod preferences_store;
mod proposals;
mod session_store;
mod skills;
mod state;
mod theme;
mod ui;

use std::path::{Path, PathBuf};

use gpui::{
    App, AppContext as _, Bounds, TaskExt as _, WindowBackgroundAppearance, WindowBounds,
    WindowOptions, px, size,
};

use crate::agent::events::{AutonomyMode, Command};
use crate::agent::loop_engine::{EngineConfig, spawn_engine};
use crate::agent::models::{build_catalog, default_model_index};
use crate::app::{AppView, UiConfig};
use crate::blood::runner::Runner;

struct Cli {
    workspace: Option<PathBuf>,
    model: Option<String>,
    mode: AutonomyMode,
    /// El modo se fijó por CLI (`--auto-approve`) o por entorno (`KITSUNE_MODE`),
    /// aunque el valor resultante sea `Ask`.
    mode_from_cli: bool,
}

fn parse_cli() -> Cli {
    let env_mode = std::env::var("KITSUNE_MODE").ok();
    let mut cli = Cli {
        workspace: std::env::var("KITSUNE_WORKSPACE").ok().map(PathBuf::from),
        model: std::env::var("KITSUNE_MODEL")
            .ok()
            .filter(|s| !s.trim().is_empty()),
        mode: match env_mode
            .as_deref()
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str()
        {
            "auto" | "auto-approve" | "autoapprove" | "autonomo" | "autónomo" => {
                AutonomyMode::AutoApprove
            }
            _ => AutonomyMode::Ask,
        },
        mode_from_cli: env_mode.is_some(),
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" | "-h" => {
                println!(
                    "Kitsune — Agent Harness (GPUI + Blood)\n\n\
                     USO:\n  kitsune-gui [OPCIONES]\n\n\
                     OPCIONES:\n  --workspace <dir>   Workspace inicial (por defecto: último usado o %USERPROFILE%\\Kitsune)\n  \
                     --model <id>        Modelo inicial (p. ej. gpt-4o-mini, claude-sonnet-4-5)\n  \
                     --auto-approve      Inicia en modo Auto-Approve (por defecto Ask)\n  \
                     --version           Muestra la versión\n  -h, --help          Muestra esta ayuda\n\n\
                     DATOS:\n  \
                     Datos globales:     %USERPROFILE%\\.kitsune (Unix: $HOME/.kitsune) o KITSUNE_HOME\n  \
                     Config del proyecto: <workspace>\\.kitsune\n  \
                     Instalación:        %LOCALAPPDATA%\\Programs\\Kitsune\n\n\
                     VARIABLES DE ENTORNO:\n  \
                     OPENAI_API_KEY, ANTHROPIC_API_KEY, NVIDIA_API_KEY, OPENROUTER_API_KEY\n  \
                     KITSUNE_API_KEY + KITSUNE_BASE_URL para endpoints compatibles\n  \
                     KITSUNE_MODEL, KITSUNE_WORKSPACE, KITSUNE_HOME, KITSUNE_MAX_STEPS\n  \
                     KITSUNE_MAX_TURN_COST, KITSUNE_BLOOD_BIN, KITSUNE_BLOOD_TOOLS"
                );
                std::process::exit(0);
            }
            "--version" | "-V" => {
                println!("kitsune-gui {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            "--auto-approve" => {
                cli.mode = AutonomyMode::AutoApprove;
                cli.mode_from_cli = true;
            }
            "--workspace" | "-w" => {
                if let Some(value) = args.next() {
                    cli.workspace = Some(PathBuf::from(value));
                }
            }
            "--model" | "-m" => {
                if let Some(value) = args.next() {
                    cli.model = Some(value);
                }
            }
            other => {
                eprintln!("Aviso: argumento ignorado: {other}");
            }
        }
    }
    cli
}

/// Migra un directorio de estado legado (`%APPDATA%\Kitsune`,
/// `%APPDATA%\KitsuneV2` o `%LOCALAPPDATA%\Kitsune`) al nuevo
/// (`%USERPROFILE%\.kitsune`).
///
/// Solo actúa si el destino no existe y el legado sí. Intenta primero un
/// `rename` (atómico y barato); si falla (p. ej. entre volúmenes distintos),
/// copia recursivamente el contenido y conserva el directorio legado como
/// respaldo. Devuelve `true` si se migró algo.
fn migrate_legacy_state_dir(new_dir: &Path, legacy_dir: &Path) -> bool {
    if new_dir.exists() || !legacy_dir.is_dir() {
        return false;
    }
    if std::fs::rename(legacy_dir, new_dir).is_ok() {
        return true;
    }
    if copy_dir_recursive(legacy_dir, new_dir).is_ok() {
        return true;
    }
    // Copia parcial fallida: se descarta el destino para reintentar en el
    // siguiente arranque sin dejar un estado a medias.
    let _ = std::fs::remove_dir_all(new_dir);
    false
}

/// Copia recursiva de archivos y subdirectorios (sin seguir symlinks).
fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if file_type.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else if file_type.is_file() {
            std::fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

/// Variable de entorno no vacía (recortada).
fn env_non_empty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// Base del perfil de usuario para el estado global (`<base>\.kitsune`).
fn default_state_base() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        if let Some(profile) = env_non_empty("USERPROFILE") {
            return Some(PathBuf::from(profile));
        }
        if let (Some(drive), Some(path)) = (env_non_empty("HOMEDRIVE"), env_non_empty("HOMEPATH")) {
            return Some(PathBuf::from(format!("{drive}{path}")));
        }
        env_non_empty("APPDATA")
            .or_else(|| env_non_empty("LOCALAPPDATA"))
            .map(PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        env_non_empty("HOME")
            .or_else(|| env_non_empty("USERPROFILE"))
            .map(PathBuf::from)
    }
}

fn push_legacy_dir(dirs: &mut Vec<PathBuf>, candidate: PathBuf, target: &Path) {
    if canonical_key(&candidate) == canonical_key(target) {
        return;
    }
    if dirs
        .iter()
        .any(|existing| canonical_key(existing) == canonical_key(&candidate))
    {
        return;
    }
    dirs.push(candidate);
}

/// Directorios legados de datos de la app que se migran al destino global.
///
/// Orden: `%APPDATA%\Kitsune` (actual), `%APPDATA%\KitsuneV2` (anterior) y
/// `%LOCALAPPDATA%\Kitsune` (si es distinto del destino).
fn legacy_state_dirs(target: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(appdata) = env_non_empty("APPDATA") {
        let base = PathBuf::from(appdata);
        push_legacy_dir(&mut dirs, base.join("Kitsune"), target);
        push_legacy_dir(&mut dirs, base.join("KitsuneV2"), target);
    }
    if let Some(local) = env_non_empty("LOCALAPPDATA") {
        push_legacy_dir(&mut dirs, PathBuf::from(local).join("Kitsune"), target);
    }
    dirs
}

/// Resuelve el directorio de estado global sin tocar el entorno real.
///
/// Si `kitsune_home` está presente se usa tal cual y no se migra nada. Si no,
/// el destino es `<default_base>\.kitsune` (o el temporal como último recurso);
/// solo si el destino aún no existe se intenta migrar `legacy_dirs` en orden.
fn state_dir_from(
    kitsune_home: Option<PathBuf>,
    default_base: Option<PathBuf>,
    legacy_dirs: &[PathBuf],
) -> PathBuf {
    if let Some(home) = kitsune_home {
        return home;
    }
    let target = default_base
        .map(|base| base.join(".kitsune"))
        .unwrap_or_else(|| std::env::temp_dir().join("kitsune"));
    if !target.exists() {
        for legacy in legacy_dirs {
            if migrate_legacy_state_dir(&target, legacy) {
                break;
            }
        }
    }
    target
}

/// Directorio global de datos/configuración de Kitsune.
///
/// - `KITSUNE_HOME` (si no está vacío) se respeta sin cambios ni migraciones.
/// - Windows: `%USERPROFILE%\.kitsune` (fallback `HOMEDRIVE`+`HOMEPATH`,
///   `%APPDATA%`, `%LOCALAPPDATA%`).
/// - Unix: `$HOME/.kitsune` (fallback `$USERPROFILE`).
/// - Último recurso: `<temp>/kitsune`.
///
/// Si el destino no existe se migran, en orden, `%APPDATA%\Kitsune`,
/// `%APPDATA%\KitsuneV2` y `%LOCALAPPDATA%\Kitsune` (si difiere del destino).
fn resolve_state_dir() -> PathBuf {
    if let Some(home) = env_non_empty("KITSUNE_HOME") {
        return PathBuf::from(home);
    }
    let base = default_state_base();
    let legacy = match base.as_deref() {
        Some(base) => legacy_state_dirs(&base.join(".kitsune")),
        None => Vec::new(),
    };
    state_dir_from(None, base, &legacy)
}

/// Quita el prefijo verbatim `\\?\` de Windows para mostrar rutas legibles.
pub fn clean_windows_path(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\")
        && rest.len() > 2
    {
        return PathBuf::from(rest);
    }
    path
}

fn blood_summary(workspace: &std::path::Path, state_dir: &std::path::Path) -> String {
    let runner = Runner::new(workspace.to_path_buf(), state_dir.to_path_buf());
    let mark = |ok: bool, fallback: &str| {
        if ok {
            "✓ Blood".to_string()
        } else {
            fallback.to_string()
        }
    };
    format!(
        "bgrep {} · bfd {} · bjq {} · blood {}",
        mark(runner.bgrep.is_some(), "fallback Rust"),
        mark(runner.bfd.is_some(), "fallback Rust"),
        mark(runner.bjq.is_some(), "fallback Rust"),
        mark(runner.blood_bin.is_some(), "no detectado")
    )
}

/// Si el cwd es `target\debug` o `target\release`, sube dos niveles hasta la raíz
/// real del proyecto para no abrir el workspace dentro de `target`.
pub fn auto_correct_workspace(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy().replace('/', "\\");
    let lower = text.trim_end_matches('\\').to_ascii_lowercase();
    if (lower.ends_with("\\target\\debug") || lower.ends_with("\\target\\release"))
        && let Some(root) = path.parent().and_then(|p| p.parent())
    {
        return root.to_path_buf();
    }
    path
}

/// Carpeta que contiene el ejecutable actual (la carpeta de instalación en la
/// app empaquetada; `target\debug|release` en desarrollo).
pub fn current_exe_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf))
}

/// Directorio personal del usuario: `USERPROFILE` (Windows), `HOME`, o
/// `HOMEDRIVE` + `HOMEPATH`.
fn home_dir() -> Option<PathBuf> {
    for var in ["USERPROFILE", "HOME"] {
        if let Ok(value) = std::env::var(var) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return Some(PathBuf::from(trimmed));
            }
        }
    }
    if let (Ok(drive), Ok(path)) = (std::env::var("HOMEDRIVE"), std::env::var("HOMEPATH")) {
        let drive = drive.trim();
        let path = path.trim();
        if !drive.is_empty() && !path.is_empty() {
            return Some(PathBuf::from(format!("{drive}{path}")));
        }
    }
    None
}

/// Clave normalizada para comparar rutas: canónica si existe (sin prefijo
/// verbatim `\\?\`), sin separador final y en minúsculas en Windows.
fn canonical_key(path: &Path) -> String {
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let cleaned = clean_windows_path(canonical);
    let mut text = cleaned
        .to_string_lossy()
        .replace('/', std::path::MAIN_SEPARATOR_STR);
    let sep = std::path::MAIN_SEPARATOR;
    while text.ends_with(sep) {
        let len = text.len();
        // Conserva la raíz (`/` en Unix, `C:\` en Windows).
        if len <= 1 || (cfg!(windows) && len <= 3) {
            break;
        }
        text.pop();
    }
    if cfg!(windows) {
        text.make_ascii_lowercase();
    }
    text
}

/// `true` si `path_key` es igual a `base_key` o está dentro de él.
fn key_is_same_or_inside(path_key: &str, base_key: &str) -> bool {
    if path_key == base_key {
        return true;
    }
    let sep = std::path::MAIN_SEPARATOR;
    if base_key.ends_with(sep) {
        return path_key.starts_with(base_key);
    }
    path_key
        .strip_prefix(base_key)
        .is_some_and(|rest| rest.starts_with(sep))
}

/// Carpeta del sistema de Windows (`%WINDIR%` / `SystemRoot`), si aplica.
fn windows_dir() -> Option<PathBuf> {
    if !cfg!(windows) {
        return None;
    }
    for var in ["WINDIR", "SystemRoot"] {
        if let Ok(value) = std::env::var(var) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return Some(PathBuf::from(trimmed));
            }
        }
    }
    None
}

/// `true` si el ejecutable vive en `target\debug` o `target\release` (build de
/// desarrollo con `cargo`): ahí la raíz del proyecto es un ancestro legítimo
/// del ejecutable y no debe tratarse como "padre de la instalación".
fn is_dev_build_dir(exe_dir: &Path) -> bool {
    let text = exe_dir.to_string_lossy().replace('/', "\\");
    let lower = text.trim_end_matches('\\').to_ascii_lowercase();
    lower.ends_with("\\target\\debug") || lower.ends_with("\\target\\release")
}

/// Directorios legados gestionados por la app (nunca válidos como workspace):
/// `%APPDATA%\Kitsune(V2)` y `%LOCALAPPDATA%\Kitsune(V2)`.
fn legacy_app_managed_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for var in ["APPDATA", "LOCALAPPDATA"] {
        if let Some(base) = env_non_empty(var) {
            let base = PathBuf::from(base);
            dirs.push(base.join("Kitsune"));
            dirs.push(base.join("KitsuneV2"));
        }
    }
    dirs
}

/// `true` si `path` es una carpeta gestionada por la app o el sistema y por
/// tanto no sirve como workspace automático: la carpeta de instalación
/// (`exe_dir`) o algo dentro de ella, el directorio de estado global
/// (`%USERPROFILE%\.kitsune`), los directorios legados de la app
/// (`%APPDATA%\Kitsune(V2)`, `%LOCALAPPDATA%\Kitsune(V2)`), una carpeta de
/// Windows (`%WINDIR%`) o la raíz de una unidad. `%USERPROFILE%\Kitsune` sí es
/// válido (es el workspace por defecto).
pub fn is_app_managed_dir(path: &Path, exe_dir: Option<&Path>, state_dir: &Path) -> bool {
    let legacy = legacy_app_managed_dirs();
    is_app_managed_dir_with(path, exe_dir, state_dir, &legacy)
}

/// Variante testeable con la lista explícita de directorios legados.
fn is_app_managed_dir_with(
    path: &Path,
    exe_dir: Option<&Path>,
    state_dir: &Path,
    legacy_dirs: &[PathBuf],
) -> bool {
    // Raíz de unidad (`C:\`, `/`).
    if path.parent().is_none() {
        return true;
    }
    let key = canonical_key(path);
    if key.is_empty() || Path::new(&key).parent().is_none() {
        return true;
    }
    if let Some(exe) = exe_dir {
        let exe_key = canonical_key(exe);
        if !exe_key.is_empty() && key_is_same_or_inside(&key, &exe_key) {
            return true;
        }
    }
    let state_key = canonical_key(state_dir);
    if !state_key.is_empty() && key_is_same_or_inside(&key, &state_key) {
        return true;
    }
    for legacy in legacy_dirs {
        let legacy_key = canonical_key(legacy);
        if !legacy_key.is_empty() && key_is_same_or_inside(&key, &legacy_key) {
            return true;
        }
    }
    if let Some(win) = windows_dir() {
        let win_key = canonical_key(&win);
        if !win_key.is_empty() && key_is_same_or_inside(&key, &win_key) {
            return true;
        }
    }
    false
}

/// Directorio existente y apto como workspace automático. Con
/// `reject_exe_ancestor` también rechaza ancestros de la instalación (p. ej.
/// `%LOCALAPPDATA%\Programs`), salvo en builds de desarrollo bajo
/// `target\debug|release`.
fn is_usable_project_dir_with(
    path: &Path,
    exe_dir: Option<&Path>,
    state_dir: &Path,
    reject_exe_ancestor: bool,
    legacy_dirs: &[PathBuf],
) -> bool {
    if !path.is_dir() {
        return false;
    }
    if is_app_managed_dir_with(path, exe_dir, state_dir, legacy_dirs) {
        return false;
    }
    if reject_exe_ancestor
        && let Some(exe) = exe_dir
        && !is_dev_build_dir(exe)
    {
        let path_key = canonical_key(path);
        let exe_key = canonical_key(exe);
        if !exe_key.is_empty() && key_is_same_or_inside(&exe_key, &path_key) {
            return false;
        }
    }
    true
}

/// Resuelve el workspace inicial sin tocar el entorno real (testeable).
///
/// Prioridad:
/// 1. `explicit` (`--workspace` / `-w` / `KITSUNE_WORKSPACE`): siempre gana.
/// 2. `cwd` si es un proyecto utilizable (auto-corrigiendo `target\debug|release`).
/// 3. `saved_workspace` (último workspace persistido) si sigue siendo válido.
/// 4. `home_dir\Kitsune` (carpeta visible del usuario; `main` la crea si falta).
/// 5. Último recurso: `<state_dir>/workspace` (nunca la carpeta de instalación).
pub fn resolve_initial_workspace_with(
    explicit: Option<PathBuf>,
    cwd: Option<PathBuf>,
    saved_workspace: Option<PathBuf>,
    exe_dir: Option<&Path>,
    state_dir: &Path,
    home_dir: Option<&Path>,
) -> PathBuf {
    let legacy = legacy_app_managed_dirs();
    resolve_initial_workspace_core(
        explicit,
        cwd,
        saved_workspace,
        exe_dir,
        state_dir,
        home_dir,
        &legacy,
    )
}

#[allow(clippy::too_many_arguments)]
fn resolve_initial_workspace_core(
    explicit: Option<PathBuf>,
    cwd: Option<PathBuf>,
    saved_workspace: Option<PathBuf>,
    exe_dir: Option<&Path>,
    state_dir: &Path,
    home_dir: Option<&Path>,
    legacy_dirs: &[PathBuf],
) -> PathBuf {
    if let Some(path) = explicit
        && !path.as_os_str().is_empty()
    {
        return auto_correct_workspace(path);
    }
    if let Some(cwd) = cwd {
        let candidate = auto_correct_workspace(cwd);
        if !candidate.as_os_str().is_empty()
            && is_usable_project_dir_with(&candidate, exe_dir, state_dir, true, legacy_dirs)
        {
            return candidate;
        }
    }
    if let Some(saved) = saved_workspace {
        let candidate = auto_correct_workspace(saved);
        if !candidate.as_os_str().is_empty()
            && is_usable_project_dir_with(&candidate, exe_dir, state_dir, true, legacy_dirs)
        {
            return candidate;
        }
    }
    if let Some(home) = home_dir
        && !home.as_os_str().is_empty()
    {
        return home.join("Kitsune");
    }
    state_dir.join("workspace")
}

/// Mica en Windows (Windows 11 lo soporta de forma nativa; GPUI cae a blur si no),
/// Blurred en el resto de plataformas.
fn preferred_window_background() -> WindowBackgroundAppearance {
    if cfg!(target_os = "windows") {
        WindowBackgroundAppearance::MicaBackdrop
    } else {
        WindowBackgroundAppearance::Blurred
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = parse_cli();
    let state_dir = resolve_state_dir();
    let _ = std::fs::create_dir_all(&state_dir);
    let saved_workspace =
        preferences_store::load_preferences(&preferences_store::preferences_path(&state_dir))
            .and_then(|prefs| prefs.workspace)
            .map(|path| path.trim().to_string())
            .filter(|path| !path.is_empty())
            .map(PathBuf::from);
    let exe_dir = current_exe_dir();
    let home = home_dir();
    let workspace = resolve_initial_workspace_with(
        cli.workspace.clone(),
        std::env::current_dir().ok(),
        saved_workspace,
        exe_dir.as_deref(),
        &state_dir,
        home.as_deref(),
    );
    // Fallback: `%USERPROFILE%\Kitsune` (o `<state_dir>/workspace` sin home
    // conocido). Si se eligió y aún no existe, se crea para que el motor
    // siempre reciba un directorio existente.
    let fallback_workspace = home
        .as_deref()
        .filter(|home| !home.as_os_str().is_empty())
        .map(|home| home.join("Kitsune"))
        .unwrap_or_else(|| state_dir.join("workspace"));
    if workspace == fallback_workspace && !workspace.is_dir() {
        let _ = std::fs::create_dir_all(&workspace);
    }
    let workspace = std::fs::canonicalize(&workspace).unwrap_or(workspace);
    let workspace = clean_windows_path(workspace);

    let models = build_catalog();
    let selected = default_model_index(&models, cli.model.as_deref());
    let model_from_cli = cli.model.is_some();
    // Modelo explícito por CLI (`--model`) o por entorno (`KITSUNE_MODEL`) para
    // que la UI lo aplique como preferencia inicial al arrancar.
    let cli_model_id = cli.model.clone().or_else(|| {
        std::env::var("KITSUNE_MODEL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    });
    let mode_from_cli = cli.mode_from_cli;
    let mode = cli.mode;
    let summary = blood_summary(&workspace, &state_dir);
    let workspace_for_config = workspace.clone();
    let state_for_config = state_dir.clone();
    let models_for_config = models.clone();

    // El runtime del motor atiende turnos del agente, refresco de MCP,
    // descubrimiento de modelos, recuperación de pánicos y E/S de archivos y
    // procesos. Hoy el trabajo pesado es E/S y red, no CPU: 2–4 hilos bastan
    // y mantienen la app ligera (menos hilos y menos memoria).
    let engine_threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2)
        .clamp(2, 4);
    let engine_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(engine_threads)
        .thread_name("kitsune-engine")
        .enable_all()
        .build()?;

    println!(
        "Kitsune — workspace: {} | modelo inicial: {} | Blood: {}",
        workspace.display(),
        models
            .get(selected)
            .map(|m| m.display.as_str())
            .unwrap_or("?"),
        summary
    );

    let run_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        gpui_platform::application().run(move |cx: &mut App| {
            gpui_component::init(cx);
            gpui_component::Theme::change(gpui_component::ThemeMode::Dark, None, cx);
            cx.bind_keys(app::key_bindings());

            let (cmd_tx, cmd_rx) = async_channel::bounded::<Command>(64);
            let (evt_tx, evt_rx) = async_channel::bounded::<crate::agent::events::AgentEvent>(8192);

            let config = EngineConfig {
                workspace: workspace_for_config.clone(),
                state_dir: state_for_config.clone(),
                models: models_for_config.clone(),
                selected_model: selected,
                mode,
            };
            {
                let _guard = engine_rt.enter();
                if let Err(err) = spawn_engine(config, cmd_rx, evt_tx) {
                    eprintln!("No se pudo arrancar el motor: {err}");
                }
            }

            let ui_config = UiConfig {
                workspace: workspace_for_config.clone(),
                state_dir: state_for_config.clone(),
                // Catálogo base (incluye el modelo local gratuito, visible sin API key);
                // los proveedores externos se van descubriendo al configurar sus claves.
                models: models_for_config.clone(),
                selected_model: selected,
                model_from_cli,
                initial_model_id: cli_model_id,
                mode,
                mode_from_cli,
                blood_summary: summary,
                cmd_tx,
                evt_rx,
                engine_rt,
            };

            let bounds = Bounds::centered(None, size(px(1240.), px(820.)), cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                // Barra de título personalizada sin bordes nativos (titlebar: None).
                titlebar: None,
                window_background: preferred_window_background(),
                is_resizable: true,
                is_minimizable: true,
                window_min_size: Some(size(px(960.), px(640.))),
                ..Default::default()
            };

            cx.open_window(options, move |window, cx| {
                let view = cx.new(|cx| AppView::new(window, cx, ui_config));
                cx.new(|cx| gpui_component::Root::new(view, window, cx))
            })
            .detach_and_log_err(cx);
            cx.activate(true);
        });
    }));
    if run_result.is_err() {
        eprintln!("La aplicación GPUI terminó con un error inesperado.");
    }
    // La UI ya se cerró: esperar como máximo 1,5 s a que el hilo escritor de
    // sesiones vuelque el último snapshot y salir sin bloquearse en hilos o
    // tareas de fondo que sigan vivos.
    let _ = crate::session_store::wait_pending_writes(std::time::Duration::from_millis(1_500));
    std::process::exit(if run_result.is_err() { 1 } else { 0 });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kitsune-ws-{tag}-{}-{}",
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

    fn subdir(base: &Path, name: &str) -> PathBuf {
        let dir = base.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn workspace_auto_corrige_target_debug_y_release() {
        let root = PathBuf::from("C:\\Users\\demo\\Kitsune");
        let debug = root.join("target").join("debug");
        let release = root.join("target").join("release");
        assert_eq!(auto_correct_workspace(debug), root);
        assert_eq!(auto_correct_workspace(release), root);
        assert_eq!(auto_correct_workspace(root.clone()), root);
    }

    #[test]
    fn cwd_carpeta_de_instalacion_se_rechaza_y_usa_guardado() {
        let base = temp_dir("install-cwd");
        let install = subdir(&base, "install");
        let state = subdir(&base, "state");
        let home = subdir(&base, "home");
        let saved = subdir(&base, "saved");

        let resolved = resolve_initial_workspace_with(
            None,
            Some(install.clone()),
            Some(saved.clone()),
            Some(&install),
            &state,
            Some(&home),
        );
        assert_eq!(resolved, saved);

        // Un ancestro de la instalación (p. ej. `%LOCALAPPDATA%\Programs`)
        // tampoco se acepta como workspace automático.
        let resolved_parent = resolve_initial_workspace_with(
            None,
            Some(base.clone()),
            Some(saved.clone()),
            Some(&install),
            &state,
            Some(&home),
        );
        assert_eq!(resolved_parent, saved);

        assert!(is_app_managed_dir(&install, Some(&install), &state));
        assert!(is_app_managed_dir(&state, Some(&install), &state));
        assert!(!is_app_managed_dir(&saved, Some(&install), &state));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn restaura_guardado_cuando_cwd_no_es_utilizable() {
        let base = temp_dir("restore-saved");
        let install = subdir(&base, "install");
        let state = subdir(&base, "state");
        let home = subdir(&base, "home");
        let saved = subdir(&base, "project");

        // cwd ausente: se restaura el último workspace guardado.
        let resolved = resolve_initial_workspace_with(
            None,
            None,
            Some(saved.clone()),
            Some(&install),
            &state,
            Some(&home),
        );
        assert_eq!(resolved, saved);

        // cwd dentro del state dir: también se restaura el guardado.
        let state_child = subdir(&state, "cache");
        let resolved_state = resolve_initial_workspace_with(
            None,
            Some(state_child),
            Some(saved.clone()),
            Some(&install),
            &state,
            Some(&home),
        );
        assert_eq!(resolved_state, saved);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn sin_guardado_usa_carpeta_kitsune_del_home() {
        let base = temp_dir("home-workspace-fallback");
        let install = subdir(&base, "install");
        let state = subdir(&base, "state");
        let home = subdir(&base, "home");
        let expected_home = home.join("Kitsune");
        let expected_state = state.join("workspace");

        // Nunca se usa la carpeta de instalación: fallback a la carpeta visible
        // `Kitsune` dentro del perfil del usuario (se crea al arrancar si falta).
        let resolved = resolve_initial_workspace_with(
            None,
            Some(install.clone()),
            None,
            Some(&install),
            &state,
            Some(&home),
        );
        assert_eq!(resolved, expected_home);

        // Guardado inexistente: tampoco cae a la carpeta de instalación.
        let stale = base.join("no-existe");
        let resolved_stale = resolve_initial_workspace_with(
            None,
            None,
            Some(stale),
            Some(&install),
            &state,
            Some(&home),
        );
        assert_eq!(resolved_stale, expected_home);

        // Guardado igual a la carpeta de instalación (bug anterior): se rechaza
        // y se usa la carpeta `Kitsune` del home.
        let resolved_install_saved = resolve_initial_workspace_with(
            None,
            Some(install.clone()),
            Some(install.clone()),
            Some(&install),
            &state,
            Some(&home),
        );
        assert_eq!(resolved_install_saved, expected_home);

        // Sin home: último recurso dentro del state dir.
        let resolved_last = resolve_initial_workspace_with(
            None,
            Some(install.clone()),
            Some(install.clone()),
            Some(&install),
            &state,
            None,
        );
        assert_eq!(resolved_last, expected_state);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn guardado_legado_en_appdata_se_rechaza_y_usa_home_kitsune() {
        let base = temp_dir("legacy-appdata-workspace");
        let install = subdir(&base, "install");
        let state = subdir(&base, "state");
        let home = subdir(&base, "home");
        let roaming = subdir(&base, "Roaming");
        let local = subdir(&base, "Local");
        let legacy_roaming = subdir(&roaming, "Kitsune");
        let legacy_saved = subdir(&legacy_roaming, "workspace");
        let legacy_roaming_v2 = subdir(&roaming, "KitsuneV2");
        let legacy_local = subdir(&local, "Kitsune");
        let legacy_local_v2 = subdir(&local, "KitsuneV2");
        let legacy_dirs = vec![
            legacy_roaming.clone(),
            legacy_roaming_v2.clone(),
            legacy_local.clone(),
            legacy_local_v2.clone(),
        ];

        // `%APPDATA%\Kitsune\workspace` (aunque exista) se rechaza como guardado.
        let resolved = resolve_initial_workspace_core(
            None,
            Some(install.clone()),
            Some(legacy_saved.clone()),
            Some(&install),
            &state,
            Some(&home),
            &legacy_dirs,
        );
        assert_eq!(resolved, home.join("Kitsune"));

        for legacy in &legacy_dirs {
            assert!(is_app_managed_dir_with(
                legacy,
                Some(&install),
                &state,
                &legacy_dirs
            ));
            let nested = subdir(legacy, "workspace");
            assert!(is_app_managed_dir_with(
                &nested,
                Some(&install),
                &state,
                &legacy_dirs
            ));
        }

        // `%USERPROFILE%\Kitsune` sí es un workspace automático válido.
        let home_workspace = subdir(&home, "Kitsune");
        assert!(!is_app_managed_dir_with(
            &home_workspace,
            Some(&install),
            &state,
            &legacy_dirs
        ));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn directorios_legados_del_entorno_se_rechazan_como_workspace() {
        let base = temp_dir("legacy-env-managed");
        let install = subdir(&base, "install");
        let state = subdir(&base, "state");
        for var in ["APPDATA", "LOCALAPPDATA"] {
            if let Some(root) = env_non_empty(var) {
                for legacy_name in ["Kitsune", "KitsuneV2"] {
                    let legacy = PathBuf::from(&root).join(legacy_name);
                    assert!(is_app_managed_dir(&legacy, Some(&install), &state));
                    assert!(is_app_managed_dir(
                        &legacy.join("workspace"),
                        Some(&install),
                        &state
                    ));
                }
            }
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn resuelve_estado_global_en_dot_kitsune_y_migra_en_orden() {
        let base = temp_dir("state-dot-kitsune");
        let home = subdir(&base, "home");
        let roaming = subdir(&base, "Roaming");
        let legacy_current = subdir(&roaming, "Kitsune");
        let legacy_old = subdir(&roaming, "KitsuneV2");
        std::fs::write(legacy_current.join("preferences.json"), "actual").unwrap();
        std::fs::write(legacy_old.join("preferences.json"), "antiguo").unwrap();

        let resolved = state_dir_from(
            None,
            Some(home.clone()),
            &[legacy_current.clone(), legacy_old.clone()],
        );
        assert_eq!(resolved, home.join(".kitsune"));
        // `%APPDATA%\Kitsune` (más reciente) gana sobre `KitsuneV2`.
        assert_eq!(
            std::fs::read_to_string(resolved.join("preferences.json")).unwrap(),
            "actual"
        );
        assert!(!legacy_current.exists());
        // El legado más antiguo no se toca si el primero ya migró.
        assert!(legacy_old.join("preferences.json").is_file());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn migra_desde_legados_alternativos_si_falta_el_actual() {
        let base = temp_dir("state-migrate-alt");
        let home = subdir(&base, "home");
        let roaming = subdir(&base, "Roaming");
        let local = subdir(&base, "Local");
        let legacy_old = subdir(&roaming, "KitsuneV2");
        std::fs::write(legacy_old.join("sessions.json"), "[]").unwrap();

        let resolved = state_dir_from(
            None,
            Some(home.clone()),
            &[
                roaming.join("Kitsune"),
                legacy_old.clone(),
                local.join("Kitsune"),
            ],
        );
        assert_eq!(resolved, home.join(".kitsune"));
        assert_eq!(
            std::fs::read_to_string(resolved.join("sessions.json")).unwrap(),
            "[]"
        );
        assert!(!legacy_old.exists());

        // Sin legados en APPDATA: se migra `%LOCALAPPDATA%\Kitsune`.
        let home2 = subdir(&base, "home2");
        let legacy_local = subdir(&local, "Kitsune");
        std::fs::write(legacy_local.join("preferences.json"), "local").unwrap();
        let resolved_local = state_dir_from(
            None,
            Some(home2.clone()),
            &[
                roaming.join("Kitsune"),
                roaming.join("KitsuneV2"),
                legacy_local.clone(),
            ],
        );
        assert_eq!(resolved_local, home2.join(".kitsune"));
        assert_eq!(
            std::fs::read_to_string(resolved_local.join("preferences.json")).unwrap(),
            "local"
        );
        assert!(!legacy_local.exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn kitsune_home_no_migra_ni_toca_legados() {
        let base = temp_dir("state-kitsune-home");
        let explicit = base.join("custom-home");
        let default_base = subdir(&base, "home");
        let legacy = subdir(&base, "Roaming").join("Kitsune");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("preferences.json"), "legado").unwrap();

        let resolved = state_dir_from(
            Some(explicit.clone()),
            Some(default_base.clone()),
            std::slice::from_ref(&legacy),
        );
        assert_eq!(resolved, explicit);
        assert!(!resolved.exists());
        assert!(!default_base.join(".kitsune").exists());
        assert!(legacy.join("preferences.json").is_file());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn estado_existente_no_migra_legados() {
        let base = temp_dir("state-existing");
        let home = subdir(&base, "home");
        let target = subdir(&home, ".kitsune");
        std::fs::write(target.join("preferences.json"), "nuevo").unwrap();
        let legacy = subdir(&base, "Roaming").join("Kitsune");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("preferences.json"), "viejo").unwrap();

        let resolved = state_dir_from(None, Some(home.clone()), std::slice::from_ref(&legacy));
        assert_eq!(resolved, target);
        assert_eq!(
            std::fs::read_to_string(resolved.join("preferences.json")).unwrap(),
            "nuevo"
        );
        assert!(legacy.join("preferences.json").is_file());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn cwd_proyecto_valido_gana_sobre_guardado() {
        let base = temp_dir("cwd-wins");
        let install = subdir(&base, "install");
        let state = subdir(&base, "state");
        let home = subdir(&base, "home");
        let saved = subdir(&base, "saved");
        let project = subdir(&base, "project");

        let resolved = resolve_initial_workspace_with(
            None,
            Some(project.clone()),
            Some(saved),
            Some(&install),
            &state,
            Some(&home),
        );
        assert_eq!(resolved, project);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn explicito_gana_sobre_cwd_guardado_y_home() {
        let base = temp_dir("explicit-wins");
        let install = subdir(&base, "install");
        let state = subdir(&base, "state");
        let home = subdir(&base, "home");
        let saved = subdir(&base, "saved");
        let project = subdir(&base, "project");
        let explicit = subdir(&base, "explicit");

        let resolved = resolve_initial_workspace_with(
            Some(explicit.clone()),
            Some(project.clone()),
            Some(saved),
            Some(&install),
            &state,
            Some(&home),
        );
        assert_eq!(resolved, explicit);

        // La elección explícita del usuario no se rechaza aunque sea la
        // carpeta de instalación (solo se auto-corrige target\debug|release).
        let resolved_install = resolve_initial_workspace_with(
            Some(install.clone()),
            Some(project),
            None,
            Some(&install),
            &state,
            Some(&home),
        );
        assert_eq!(resolved_install, install);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn build_de_desarrollo_permite_raiz_del_proyecto() {
        let base = temp_dir("dev-root");
        let project = subdir(&base, "repo");
        let exe_dir = project.join("target").join("debug");
        std::fs::create_dir_all(&exe_dir).unwrap();
        let state = subdir(&base, "state");
        let home = subdir(&base, "home");

        let resolved = resolve_initial_workspace_with(
            None,
            Some(project.clone()),
            None,
            Some(&exe_dir),
            &state,
            Some(&home),
        );
        assert_eq!(resolved, project);

        // cwd en `target\debug` se auto-corrige a la raíz del proyecto.
        let resolved_from_target = resolve_initial_workspace_with(
            None,
            Some(exe_dir.clone()),
            None,
            Some(&exe_dir),
            &state,
            Some(&home),
        );
        assert_eq!(resolved_from_target, project);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn migra_directorio_de_estado_legado() {
        let base = temp_dir("migrate-state");
        let legacy = base.join("KitsuneV2");
        let target = base.join("Kitsune");
        std::fs::create_dir_all(legacy.join("sesiones")).unwrap();
        std::fs::write(legacy.join("preferences.json"), r#"{"workspace":null}"#).unwrap();
        std::fs::write(legacy.join("sesiones").join("demo.json"), "hola").unwrap();

        assert!(migrate_legacy_state_dir(&target, &legacy));
        assert_eq!(
            std::fs::read_to_string(target.join("preferences.json")).unwrap(),
            r#"{"workspace":null}"#
        );
        assert_eq!(
            std::fs::read_to_string(target.join("sesiones").join("demo.json")).unwrap(),
            "hola"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn no_migra_si_el_destino_ya_existe() {
        let base = temp_dir("migrate-state-existing");
        let legacy = base.join("KitsuneV2");
        let target = base.join("Kitsune");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("viejo.txt"), "viejo").unwrap();
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("nuevo.txt"), "nuevo").unwrap();

        assert!(!migrate_legacy_state_dir(&target, &legacy));
        assert!(target.join("nuevo.txt").is_file());
        assert!(!target.join("viejo.txt").exists());
        // El directorio legado no se toca cuando el destino ya existe.
        assert!(legacy.join("viejo.txt").is_file());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn sin_legado_no_hay_migracion() {
        let base = temp_dir("migrate-state-none");
        let legacy = base.join("KitsuneV2");
        let target = base.join("Kitsune");
        assert!(!migrate_legacy_state_dir(&target, &legacy));
        assert!(!target.exists());
        let _ = std::fs::remove_dir_all(&base);
    }
}
