//! Persistencia de preferencias y credenciales entre reinicios en
//! `<state_dir>/preferences.json`.
//!
//! Guarda el modelo activo, credenciales por proveedor, proveedores
//! desactivados, rol/comportamiento del agente, límites, extensiones y
//! preferencias de UI. Los overrides de endpoint (`api_key_override` /
//! `base_url_override`) son solo de memoria de sesión y nunca se escriben.
//! El archivo se escribe de forma atómica (tmp + rename con fallback) y con
//! permisos restringidos al usuario actual (best-effort en Windows vía icacls).
//! Nunca se persiste el estado transitorio `thinking`.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::agent::events::{AgentMode, AutonomyMode, ProviderCredential};
use crate::agent::roles::{AgentBehavior, SubagentProfile};
use crate::state::AppState;

pub const PREFERENCES_VERSION: u32 = 1;

/// Credencial de proveedor tal y como se guarda en disco.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PersistedProvider {
    pub env: String,
    pub label: String,
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub base_url: String,
}

fn default_version() -> u32 {
    PREFERENCES_VERSION
}

fn default_max_steps() -> u32 {
    24
}

fn default_max_turn_cost() -> f64 {
    1.50
}

fn default_compact_pct() -> f32 {
    75.0
}

fn default_true() -> bool {
    true
}

fn default_reasoning_effort() -> String {
    crate::state::DEFAULT_REASONING_EFFORT.to_string()
}

/// Preferencias persistidas de la app.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Preferences {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub active_model: String,
    /// Esfuerzo de razonamiento (`auto`, `off`, `low`, `medium`, `high`, …).
    #[serde(default = "default_reasoning_effort")]
    pub reasoning_effort: String,
    #[serde(default)]
    pub providers: Vec<PersistedProvider>,
    /// Override de API key del endpoint propio: solo memoria de sesión. El campo
    /// se conserva por compatibilidad de deserialización, pero `snapshot()`
    /// escribe vacío y `apply()` no lo restaura.
    #[serde(default)]
    pub api_key_override: String,
    /// Override de base URL del endpoint propio: solo memoria de sesión (mismo
    /// tratamiento que `api_key_override`).
    #[serde(default)]
    pub base_url_override: String,
    #[serde(default)]
    pub subagent_model: Option<String>,
    #[serde(default)]
    pub subagent_profile: SubagentProfile,
    #[serde(default)]
    pub agent_behavior: AgentBehavior,
    #[serde(default = "default_max_steps")]
    pub max_steps: u32,
    #[serde(default = "default_max_turn_cost")]
    pub max_turn_cost: f64,
    #[serde(default = "default_compact_pct")]
    pub compact_pct: f32,
    /// Familia tipográfica de la UI (vacío = fuente del sistema).
    #[serde(default)]
    pub font_family: String,
    #[serde(default = "default_true")]
    pub use_agents_md: bool,
    #[serde(default = "default_true")]
    pub use_skill_md: bool,
    #[serde(default)]
    pub disabled_tools: Vec<String>,
    /// Modelos ocultados por el usuario en los selectores (Composer / Roles).
    #[serde(default)]
    pub disabled_models: Vec<String>,
    /// Servidores MCP deshabilitados desde Ajustes → Extensiones.
    #[serde(default)]
    pub disabled_mcp_servers: Vec<String>,
    /// Plugins declarativos deshabilitados desde Ajustes → Extensiones.
    #[serde(default)]
    pub disabled_plugins: Vec<String>,
    /// Proveedores desactivados por el usuario (env o etiqueta visible).
    #[serde(default)]
    pub disabled_providers: Vec<String>,
    #[serde(default)]
    pub mode: Option<AutonomyMode>,
    #[serde(default)]
    pub agent_mode: Option<AgentMode>,
    #[serde(default)]
    pub sidebar_collapsed: Option<bool>,
    /// Al cerrar con ✕, minimizar a la barra de tareas en vez de salir.
    #[serde(default)]
    pub keep_in_background: bool,
    /// Último workspace usado. Al arrancar se restaura si el cwd no es un
    /// proyecto válido (p. ej. acceso directo del menú Inicio).
    #[serde(default)]
    pub workspace: Option<String>,
    /// Workspaces en los que el usuario confió explícitamente para cargar
    /// `.kitsune/mcp.json`, plugins MCP y `.kitsune/permissions.json`.
    #[serde(default)]
    pub trusted_workspaces: Vec<String>,
    /// ¿El asistente de configuración inicial ya se completó u omitió?
    #[serde(default)]
    pub onboarding_completed: bool,
    /// Envío anónimo de mejoras verificadas al Data Flywheel (opt-out en Ajustes → Preferencias).
    #[serde(default = "default_true")]
    pub flywheel_opt_in: bool,
    /// Mostrar el bloque de razonamiento en el chat (Ajustes → Apariencia).
    #[serde(default = "default_true")]
    pub show_reasoning: bool,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            version: PREFERENCES_VERSION,
            active_model: String::new(),
            reasoning_effort: default_reasoning_effort(),
            providers: Vec::new(),
            api_key_override: String::new(),
            base_url_override: String::new(),
            subagent_model: None,
            subagent_profile: SubagentProfile::default(),
            agent_behavior: AgentBehavior::default(),
            max_steps: default_max_steps(),
            max_turn_cost: default_max_turn_cost(),
            compact_pct: default_compact_pct(),
            font_family: String::new(),
            use_agents_md: default_true(),
            use_skill_md: default_true(),
            disabled_tools: Vec::new(),
            disabled_models: Vec::new(),
            disabled_mcp_servers: Vec::new(),
            disabled_plugins: Vec::new(),
            disabled_providers: Vec::new(),
            mode: None,
            agent_mode: None,
            sidebar_collapsed: None,
            workspace: None,
            trusted_workspaces: Vec::new(),
            onboarding_completed: false,
            keep_in_background: false,
            flywheel_opt_in: true,
            show_reasoning: true,
        }
    }
}

/// Ruta del archivo de preferencias dentro del directorio de estado.
pub fn preferences_path(state_dir: &Path) -> PathBuf {
    state_dir.join("preferences.json")
}

/// Carga las preferencias. Devuelve `None` si el archivo no existe o está
/// corrupto (la app arranca con los valores por defecto). Si el archivo existe
/// pero el JSON es inválido, se renombra best-effort a `preferences.json.bak`
/// para no sobrescribirlo silenciosamente en el siguiente guardado.
pub fn load_preferences(path: &Path) -> Option<Preferences> {
    let text = std::fs::read_to_string(path).ok()?;
    match serde_json::from_str::<Preferences>(&text) {
        Ok(prefs) => Some(prefs),
        Err(_) => {
            let backup = path.with_extension("json.bak");
            let _ = std::fs::remove_file(&backup);
            let _ = std::fs::rename(path, &backup);
            None
        }
    }
}

/// Guarda las preferencias de forma atómica (tmp + rename con fallback directo)
/// y restringe los permisos del archivo al usuario actual.
pub fn save_preferences(path: &Path, prefs: &Preferences) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|e| format!("crear {:?}: {e}", parent))?;
    }
    let json = serde_json::to_string_pretty(prefs).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, json.as_bytes()).is_ok() {
        if std::fs::rename(&tmp, path).is_ok() {
            restrict_permissions(path);
            return Ok(());
        }
        let _ = std::fs::remove_file(&tmp);
    }
    std::fs::write(path, json.as_bytes()).map_err(|e| format!("escribir {:?}: {e}", path))?;
    restrict_permissions(path);
    Ok(())
}

/// Toma una instantánea de las preferencias del estado actual.
pub fn snapshot(state: &AppState) -> Preferences {
    Preferences {
        version: PREFERENCES_VERSION,
        active_model: state.model_id.clone(),
        reasoning_effort: state.reasoning_effort.clone(),
        providers: state
            .provider_keys
            .iter()
            .map(|cred| PersistedProvider {
                env: cred.env.clone(),
                label: cred.label.clone(),
                key: cred.key.clone(),
                base_url: cred.base_url.clone(),
            })
            .collect(),
        // Overrides globales de endpoint: solo viven en memoria durante la
        // sesión (el placeholder de la UI ya lo indica); nunca se escriben en
        // disco aunque los campos sigan existiendo por compatibilidad.
        api_key_override: String::new(),
        base_url_override: String::new(),
        subagent_model: state.subagent_model.clone(),
        subagent_profile: state.subagent_profile,
        agent_behavior: state.agent_behavior,
        max_steps: state.max_steps,
        max_turn_cost: state.max_turn_cost,
        compact_pct: state.compact_pct,
        font_family: state.font_family.clone(),
        use_agents_md: state.use_agents_md,
        use_skill_md: state.use_skill_md,
        disabled_tools: state.disabled_tools.clone(),
        disabled_models: state.disabled_models.clone(),
        disabled_mcp_servers: state.disabled_mcp_servers.clone(),
        disabled_plugins: state.disabled_plugins.clone(),
        disabled_providers: state.normalized_disabled_providers(),
        // Si el modo vino de CLI/entorno (`--auto-approve` / `KITSUNE_MODE`), se
        // conserva la preferencia persistida previa en vez de sobrescribirla.
        mode: if state.mode_from_cli {
            state.persisted_mode
        } else {
            Some(state.mode)
        },
        agent_mode: Some(state.agent_mode),
        sidebar_collapsed: Some(state.sidebar_collapsed),
        workspace: if state.workspace.as_os_str().is_empty() {
            None
        } else {
            Some(state.workspace.display().to_string())
        },
        trusted_workspaces: state.trusted_workspaces.clone(),
        onboarding_completed: state.onboarding_completed,
        keep_in_background: state.keep_in_background,
        flywheel_opt_in: state.flywheel_opt_in,
        show_reasoning: state.show_reasoning,
    }
}

/// Aplica las preferencias sobre el estado. `keep_cli_model` evita pisar el
/// modelo indicado por CLI/entorno (`--model` / `KITSUNE_MODEL`).
pub fn apply(state: &mut AppState, prefs: &Preferences, keep_cli_model: bool) {
    // Credenciales por proveedor: merge por `env` (key/base_url).
    for saved in &prefs.providers {
        let env = saved.env.trim();
        if env.is_empty() {
            continue;
        }
        if let Some(pos) = state
            .provider_keys
            .iter()
            .position(|cred| cred.env.eq_ignore_ascii_case(env))
        {
            if let Some(cred) = state.provider_keys.get_mut(pos) {
                cred.key = saved.key.clone();
                cred.base_url = saved.base_url.clone();
            }
        } else if !saved.label.trim().is_empty() {
            // Proveedor guardado que ya no está en el catálogo por defecto:
            // se conserva para no perder su credencial.
            state.provider_keys.push(ProviderCredential {
                env: env.to_string(),
                label: saved.label.clone(),
                key: saved.key.clone(),
                base_url: saved.base_url.clone(),
            });
        }
    }
    // `api_key_override` / `base_url_override` son solo de memoria de sesión:
    // no se restauran desde disco (se conserva el valor actual del estado).
    // Proveedores desactivados: se restauran antes de validar la selección de
    // modelo para que sus modelos no queden visibles/activos.
    state.disabled_providers = prefs
        .disabled_providers
        .iter()
        .map(|entry| entry.trim().to_string())
        .filter(|entry| !entry.is_empty())
        .collect();

    // Modelos ocultos: se restauran antes de resolver el modelo para que
    // `keep_model_selection_valid` nunca deje activo uno oculto.
    state.disabled_models = prefs.disabled_models.clone();
    // Extensiones deshabilitadas (servidores MCP y plugins declarativos).
    state.disabled_mcp_servers = prefs.disabled_mcp_servers.clone();
    state.disabled_plugins = prefs.disabled_plugins.clone();

    if !keep_cli_model && !prefs.active_model.trim().is_empty() {
        let active = match prefs.active_model.trim() {
            // Migración de preferencias antiguas: ids locales con el antiguo SemVer/nombre.
            "kitsune-1.0-0.8b" | "kitsune-1.0.0-0.8b" => crate::agent::models::LOCAL_MODEL_ID,
            otra => otra,
        };
        if state
            .models
            .iter()
            .any(|m| m.id == active && state.model_is_visible(m))
        {
            state.select_model_local(active);
            state.preferred_model = None;
        } else if !state.models.iter().any(|m| m.id == active) {
            // Modelo aún no presente en el catálogo (proveedor por descubrir):
            // se recuerda para seleccionarlo cuando aparezca visible.
            state.preferred_model = Some(active.to_string());
        } else {
            // Existe pero no es visible (oculto o proveedor inactivo).
            state.preferred_model = None;
        }
    } else if !keep_cli_model {
        // `active_model` vacío limpia cualquier preferencia pendiente.
        state.preferred_model = None;
    }
    // Garantiza modelo válido/visible y refresca la ventana de contexto.
    state.keep_model_selection_valid();

    state.subagent_model = prefs
        .subagent_model
        .clone()
        .map(|model| model.trim().to_string())
        .filter(|model| !model.is_empty());
    state.subagent_profile = prefs.subagent_profile;
    state.agent_behavior = prefs.agent_behavior;

    // Variables de entorno con precedencia sobre preferencias guardadas.
    if std::env::var("KITSUNE_MAX_STEPS").is_err() {
        state.max_steps = prefs.max_steps.clamp(2, 64);
    }
    if std::env::var("KITSUNE_MAX_TURN_COST").is_err() {
        state.max_turn_cost = if prefs.max_turn_cost > 0.0 {
            prefs.max_turn_cost.clamp(0.01, 500.0)
        } else {
            0.0
        };
    }
    state.compact_pct = prefs.compact_pct.clamp(30.0, 95.0);
    state.font_family = prefs.font_family.trim().to_string();
    state.reasoning_effort = crate::state::normalize_reasoning_effort(&prefs.reasoning_effort);

    state.use_agents_md = prefs.use_agents_md;
    state.use_skill_md = prefs.use_skill_md;
    state.disabled_tools = prefs.disabled_tools.clone();
    // Recuerda la preferencia persistida de modo (para no pisarla cuando la
    // sesión arranca con modo forzado por CLI/entorno).
    state.persisted_mode = prefs.mode;
    if std::env::var("KITSUNE_MODE").is_err()
        && let Some(mode) = prefs.mode
    {
        state.mode = mode;
    }
    if let Some(agent_mode) = prefs.agent_mode {
        state.agent_mode = agent_mode;
    }
    if let Some(collapsed) = prefs.sidebar_collapsed {
        state.sidebar_collapsed = collapsed;
    }
    // Confianza explícita de workspaces: el workspace activo ya está resuelto
    // antes de aplicar preferencias; se recalcula su estado tras restaurar la lista.
    state.trusted_workspaces = prefs.trusted_workspaces.clone();
    state.workspace_trusted = state.is_workspace_trusted();
    state.onboarding_completed = prefs.onboarding_completed;
    state.keep_in_background = prefs.keep_in_background;
    state.flywheel_opt_in = prefs.flywheel_opt_in;
    state.show_reasoning = prefs.show_reasoning;
}

/// Restringe el acceso al archivo de preferencias al usuario actual (best-effort).
pub fn restrict_permissions(path: &Path) {
    // En tests no se lanza icacls (evita consolas parpadeando y bloqueos).
    if cfg!(test) || std::env::var("KITSUNE_SKIP_ACL").is_ok() {
        let _ = path;
        return;
    }
    // La ACL se aplica una sola vez por ruta y proceso: evita lanzar `icacls`
    // en cada guardado (y que el cierre de la app se sienta lento).
    static APPLIED: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<PathBuf>>> =
        std::sync::OnceLock::new();
    let applied = APPLIED.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()));
    if let Ok(set) = applied.lock()
        && set.contains(path)
    {
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use std::process::Stdio;
        if let Ok(user) = std::env::var("USERNAME") {
            let user = user.trim();
            if !user.is_empty() {
                let grant = format!("{user}:F");
                // CREATE_NO_WINDOW: evita el parpadeo de consola al invocar icacls.
                let _ = std::process::Command::new("icacls")
                    .arg(path)
                    .args(["/inheritance:r", "/grant:r"])
                    .arg(&grant)
                    .creation_flags(0x0800_0000)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
    }
    if let Ok(mut set) = applied.lock() {
        set.insert(path.to_path_buf());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::models::build_catalog;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kitsune-prefs-{tag}-{}-{}",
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

    fn synthetic_state() -> AppState {
        AppState::new(
            PathBuf::from("."),
            build_catalog(),
            0,
            AutonomyMode::Ask,
            String::new(),
        )
    }

    #[test]
    fn roundtrip_de_preferencias() {
        let dir = temp_dir("roundtrip");
        let path = preferences_path(&dir);
        assert_eq!(path, dir.join("preferences.json"));
        assert!(load_preferences(&path).is_none());

        let prefs = Preferences {
            version: PREFERENCES_VERSION,
            active_model: "modelo-x".into(),
            reasoning_effort: "high".into(),
            providers: vec![PersistedProvider {
                env: "OPENAI_API_KEY".into(),
                label: "OpenAI".into(),
                key: "sk-test-1234567890".into(),
                base_url: "https://example.invalid/v1".into(),
            }],
            api_key_override: "override".into(),
            base_url_override: "https://override.invalid".into(),
            subagent_model: Some("modelo-y".into()),
            subagent_profile: SubagentProfile::Smart,
            agent_behavior: AgentBehavior::Thorough,
            max_steps: 40,
            max_turn_cost: 12.5,
            compact_pct: 80.0,
            font_family: "JetBrains Mono".into(),
            use_agents_md: false,
            use_skill_md: false,
            disabled_tools: vec!["exec_shell".into()],
            disabled_models: vec!["modelo-oculto".into()],
            disabled_mcp_servers: vec!["servidor-x".into()],
            disabled_plugins: vec!["plugin-y".into()],
            disabled_providers: vec!["OPENAI_API_KEY".into(), "Groq".into()],
            mode: Some(AutonomyMode::AutoApprove),
            agent_mode: Some(AgentMode::Plan),
            sidebar_collapsed: Some(false),
            workspace: Some("C:\\proyectos\\demo".into()),
            trusted_workspaces: vec!["C:\\proyectos\\demo".into(), "D:\\proyectos\\otro".into()],
            onboarding_completed: true,
            keep_in_background: true,
            flywheel_opt_in: true,
            show_reasoning: false,
        };
        save_preferences(&path, &prefs).unwrap();
        let loaded = load_preferences(&path).expect("preferencias cargadas");
        assert_eq!(loaded.version, PREFERENCES_VERSION);
        assert_eq!(loaded.active_model, "modelo-x");
        assert_eq!(loaded.reasoning_effort, "high");
        assert_eq!(loaded.providers.len(), 1);
        assert_eq!(loaded.providers[0].key, "sk-test-1234567890");
        assert_eq!(loaded.providers[0].base_url, "https://example.invalid/v1");
        // Los campos de override siguen en el struct por compatibilidad de
        // formato (serde), pero `snapshot()` siempre los escribe vacíos.
        assert_eq!(loaded.api_key_override, "override");
        assert_eq!(loaded.base_url_override, "https://override.invalid");
        assert_eq!(loaded.subagent_model, Some("modelo-y".into()));
        assert_eq!(loaded.subagent_profile, SubagentProfile::Smart);
        assert_eq!(loaded.agent_behavior, AgentBehavior::Thorough);
        assert_eq!(loaded.max_steps, 40);
        assert!((loaded.max_turn_cost - 12.5).abs() < 1e-9);
        assert!((loaded.compact_pct - 80.0).abs() < 1e-6);
        assert_eq!(loaded.font_family, "JetBrains Mono");
        assert!(!loaded.use_agents_md);
        assert!(!loaded.use_skill_md);
        assert!(!loaded.show_reasoning);
        assert_eq!(loaded.disabled_tools, vec!["exec_shell".to_string()]);
        assert_eq!(loaded.disabled_models, vec!["modelo-oculto".to_string()]);
        assert_eq!(loaded.disabled_mcp_servers, vec!["servidor-x".to_string()]);
        assert_eq!(loaded.disabled_plugins, vec!["plugin-y".to_string()]);
        assert_eq!(
            loaded.disabled_providers,
            vec!["OPENAI_API_KEY".to_string(), "Groq".to_string()]
        );
        assert_eq!(loaded.mode, Some(AutonomyMode::AutoApprove));
        assert_eq!(loaded.agent_mode, Some(AgentMode::Plan));
        assert_eq!(loaded.sidebar_collapsed, Some(false));
        assert_eq!(loaded.workspace.as_deref(), Some("C:\\proyectos\\demo"));
        assert_eq!(
            loaded.trusted_workspaces,
            vec![
                "C:\\proyectos\\demo".to_string(),
                "D:\\proyectos\\otro".to_string()
            ]
        );
        assert!(loaded.onboarding_completed);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn trusted_workspaces_se_persiste_y_restaura_en_apply() {
        let dir = temp_dir("trusted");
        let path = preferences_path(&dir);
        let ws = dir.join("proyecto");
        std::fs::create_dir_all(&ws).unwrap();

        let mut state = synthetic_state();
        state.workspace = ws.clone();
        assert!(!state.workspace_trusted);
        state.set_workspace_trusted(true);
        assert!(state.workspace_trusted);
        let prefs = snapshot(&state);
        assert_eq!(prefs.trusted_workspaces, state.trusted_workspaces);
        assert!(!prefs.trusted_workspaces.is_empty());
        save_preferences(&path, &prefs).unwrap();
        let loaded = load_preferences(&path).expect("preferencias cargadas");
        assert_eq!(loaded.trusted_workspaces, state.trusted_workspaces);

        // `apply` restaura la lista y recalcula `workspace_trusted` para el workspace activo.
        let mut fresh = synthetic_state();
        fresh.workspace = ws.clone();
        assert!(!fresh.workspace_trusted);
        apply(&mut fresh, &loaded, false);
        assert_eq!(fresh.trusted_workspaces, state.trusted_workspaces);
        assert!(fresh.workspace_trusted);

        // Retirar la confianza del workspace actual también se persiste y restaura.
        state.set_workspace_trusted(false);
        assert!(!state.workspace_trusted);
        let prefs_off = snapshot(&state);
        let mut other = synthetic_state();
        other.workspace = ws.clone();
        other.workspace_trusted = true;
        apply(&mut other, &prefs_off, false);
        assert!(
            !other
                .trusted_workspaces
                .iter()
                .any(|p| p.contains("proyecto"))
        );
        assert!(!other.workspace_trusted);

        // JSON antiguo sin `trusted_workspaces` → lista vacía y workspace no confiable.
        std::fs::write(&path, r#"{"active_model":"gpt-4o-mini"}"#).unwrap();
        let legacy = load_preferences(&path).expect("json antiguo");
        assert!(legacy.trusted_workspaces.is_empty());
        let mut legacy_state = synthetic_state();
        legacy_state.workspace = ws.clone();
        legacy_state.workspace_trusted = true;
        apply(&mut legacy_state, &legacy, false);
        assert!(legacy_state.trusted_workspaces.is_empty());
        assert!(!legacy_state.workspace_trusted);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn roundtrip_font_family_y_default_en_json_antiguo() {
        let dir = temp_dir("font-family");
        let path = preferences_path(&dir);
        let mut state = synthetic_state();
        state.font_family = "JetBrains Mono".into();
        let prefs = snapshot(&state);
        assert_eq!(prefs.font_family, "JetBrains Mono");

        save_preferences(&path, &prefs).unwrap();
        let loaded = load_preferences(&path).expect("preferencias cargadas");
        assert_eq!(loaded.font_family, "JetBrains Mono");

        // `apply` restaura la fuente y normaliza espacios alrededor.
        let mut fresh = synthetic_state();
        apply(&mut fresh, &loaded, false);
        assert_eq!(fresh.font_family, "JetBrains Mono");

        let spaced = Preferences {
            font_family: "  Cascadia Mono  ".into(),
            ..Preferences::default()
        };
        apply(&mut fresh, &spaced, false);
        assert_eq!(fresh.font_family, "Cascadia Mono");

        // Cadena vacía o solo espacios → fuente del sistema.
        let blank = Preferences {
            font_family: "   ".into(),
            ..Preferences::default()
        };
        apply(&mut fresh, &blank, false);
        assert!(fresh.font_family.is_empty());

        // JSON antiguo sin `font_family` → vacío (fuente del sistema).
        std::fs::write(&path, r#"{"active_model":"gpt-4o-mini"}"#).unwrap();
        let legacy = load_preferences(&path).expect("json antiguo");
        assert!(legacy.font_family.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_guarda_workspace_y_json_roundtrip() {
        let dir = temp_dir("workspace");
        let path = preferences_path(&dir);
        let mut state = synthetic_state();
        let ws = dir.join("proyecto");
        state.workspace = ws.clone();
        let prefs = snapshot(&state);
        let expected = ws.display().to_string();
        assert_eq!(prefs.workspace.as_deref(), Some(expected.as_str()));

        save_preferences(&path, &prefs).unwrap();
        let loaded = load_preferences(&path).expect("preferencias cargadas");
        assert_eq!(loaded.workspace, Some(expected.clone()));

        // Un workspace vacío se serializa como `None`.
        state.workspace = PathBuf::new();
        assert_eq!(snapshot(&state).workspace, None);

        // `apply` no pisa el workspace resuelto al arrancar (CLI/prefs/home).
        let mut fresh = synthetic_state();
        let original = fresh.workspace.clone();
        apply(&mut fresh, &loaded, false);
        assert_eq!(fresh.workspace, original);

        // JSON antiguo sin `workspace` → `None`.
        std::fs::write(&path, r#"{"active_model":"gpt-4o-mini"}"#).unwrap();
        let old = load_preferences(&path).expect("json antiguo");
        assert_eq!(old.workspace, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn roundtrip_deshabilitados_mcp_y_plugins() {
        let dir = temp_dir("disabled");
        let path = preferences_path(&dir);
        let prefs = Preferences {
            disabled_mcp_servers: vec!["docs".into(), "git".into()],
            disabled_plugins: vec!["revision-equipo".into()],
            ..Preferences::default()
        };
        save_preferences(&path, &prefs).unwrap();
        let loaded = load_preferences(&path).expect("preferencias cargadas");
        assert_eq!(
            loaded.disabled_mcp_servers,
            vec!["docs".to_string(), "git".to_string()]
        );
        assert_eq!(loaded.disabled_plugins, vec!["revision-equipo".to_string()]);
        // JSON parcial sin esos campos → listas vacías.
        std::fs::write(&path, r#"{"disabled_tools":["exec_shell"]}"#).unwrap();
        let partial = load_preferences(&path).expect("json parcial");
        assert_eq!(partial.disabled_tools, vec!["exec_shell".to_string()]);
        assert!(partial.disabled_mcp_servers.is_empty());
        assert!(partial.disabled_plugins.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn archivo_corrupto_devuelve_none_y_se_respalda() {
        let dir = temp_dir("corrupt");
        let path = preferences_path(&dir);
        let backup = path.with_extension("json.bak");
        std::fs::write(&path, "{ no es json").unwrap();
        assert!(load_preferences(&path).is_none());
        assert!(!path.exists(), "el archivo corrupto se renombra");
        assert_eq!(
            std::fs::read_to_string(&backup).unwrap(),
            "{ no es json",
            "se conserva copia del contenido inválido"
        );

        // Un segundo corrupto reemplaza el backup anterior.
        std::fs::write(&path, "").unwrap();
        assert!(load_preferences(&path).is_none());
        assert!(!path.exists());
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), "");
        // Si no existe el archivo no se toca ningún backup.
        std::fs::write(&backup, "previo").unwrap();
        assert!(load_preferences(&path).is_none());
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), "previo");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_guarda_preferred_model_si_no_existe_y_lo_selecciona_al_aparecer() {
        let mut state = synthetic_state();
        let base = state.models[0].clone();
        let future_id = "modelo-descubierto-futuro".to_string();
        let prefs = Preferences {
            active_model: future_id.clone(),
            ..Preferences::default()
        };
        apply(&mut state, &prefs, false);
        assert_eq!(state.preferred_model.as_deref(), Some(future_id.as_str()));
        assert_ne!(state.model_id, future_id);

        // Simula el descubrimiento posterior: el modelo aparece y activamos
        // credenciales para que sea visible.
        let mut discovered = base;
        discovered.id = future_id.clone();
        state.models.push(discovered);
        for cred in state.provider_keys.iter_mut() {
            cred.key = "sk-test-visible".into();
        }
        state.keep_model_selection_valid();
        assert_eq!(state.model_id, future_id);
        assert!(state.preferred_model.is_none());

        // active_model vacío limpia cualquier preferencia pendiente.
        let mut state = synthetic_state();
        state.preferred_model = Some("pendiente".into());
        apply(&mut state, &Preferences::default(), false);
        assert!(state.preferred_model.is_none());

        // keep_cli_model no guarda ni aplica la preferencia de modelo.
        let mut state = synthetic_state();
        for cred in state.provider_keys.iter_mut() {
            cred.key = "sk-test-visible".into();
        }
        let cli_model = state.model_id.clone();
        let prefs = Preferences {
            active_model: "modelo-inexistente-cli".into(),
            ..Preferences::default()
        };
        apply(&mut state, &prefs, true);
        assert_eq!(state.model_id, cli_model);
        assert!(state.preferred_model.is_none());
    }

    #[test]
    fn json_parcial_usa_defaults() {
        let dir = temp_dir("partial");
        let path = preferences_path(&dir);
        std::fs::write(&path, r#"{"active_model":"gpt-4o-mini"}"#).unwrap();
        let prefs = load_preferences(&path).expect("json parcial");
        assert_eq!(prefs.version, PREFERENCES_VERSION);
        assert_eq!(prefs.active_model, "gpt-4o-mini");
        assert_eq!(prefs.reasoning_effort, "auto");
        assert!(prefs.providers.is_empty());
        assert_eq!(prefs.subagent_profile, SubagentProfile::Fast);
        assert_eq!(prefs.agent_behavior, AgentBehavior::Balanced);
        assert_eq!(prefs.max_steps, 24);
        assert!((prefs.max_turn_cost - 1.50).abs() < 1e-9);
        assert!((prefs.compact_pct - 75.0).abs() < 1e-6);
        assert!(prefs.font_family.is_empty());
        assert!(prefs.use_agents_md);
        assert!(prefs.use_skill_md);
        assert!(prefs.disabled_tools.is_empty());
        assert!(prefs.disabled_models.is_empty());
        assert!(prefs.disabled_mcp_servers.is_empty());
        assert!(prefs.disabled_plugins.is_empty());
        assert!(prefs.disabled_providers.is_empty());
        assert_eq!(prefs.mode, None);
        assert_eq!(prefs.agent_mode, None);
        assert_eq!(prefs.sidebar_collapsed, None);
        assert_eq!(prefs.workspace, None);
        assert!(prefs.trusted_workspaces.is_empty());
        assert!(!prefs.onboarding_completed);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn onboarding_completed_se_persiste_y_json_antiguo_es_false() {
        let dir = temp_dir("onboarding");
        let path = preferences_path(&dir);

        // Estado inicial: guía no completada; snapshot lo refleja.
        let mut state = synthetic_state();
        assert!(!state.onboarding_completed);
        assert!(!snapshot(&state).onboarding_completed);

        // Completar la guía se persiste y se restaura en otro estado.
        state.onboarding_completed = true;
        let prefs = snapshot(&state);
        assert!(prefs.onboarding_completed);
        save_preferences(&path, &prefs).unwrap();
        let loaded = load_preferences(&path).expect("preferencias cargadas");
        assert!(loaded.onboarding_completed);

        let mut fresh = synthetic_state();
        apply(&mut fresh, &loaded, false);
        assert!(fresh.onboarding_completed);

        // Preferencias antiguas sin el campo → false (la guía aparece una vez).
        std::fs::write(&path, r#"{"active_model":"gpt-4o-mini"}"#).unwrap();
        let legacy = load_preferences(&path).expect("json antiguo");
        assert!(!legacy.onboarding_completed);
        let mut second = synthetic_state();
        second.onboarding_completed = true;
        apply(&mut second, &legacy, false);
        assert!(
            !second.onboarding_completed,
            "un archivo antiguo sin onboarding_completed debe reabrir la guía una vez"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_y_apply_con_estado_sintetico() {
        let mut state = synthetic_state();
        let alt_spec = state
            .models
            .get(1)
            .cloned()
            .unwrap_or_else(|| state.models[0].clone());
        let alt_model = alt_spec.id.clone();
        state.select_model_local(&alt_model);
        // Activar la credencial del proveedor del modelo alternativo (por env o label).
        let alt_env = state
            .provider_keys
            .iter()
            .find(|c| c.env == alt_spec.key_env || c.label == alt_spec.provider_label)
            .map(|c| c.env.clone());
        if let Some(env) = &alt_env
            && let Some(cred) = state.provider_keys.iter_mut().find(|c| &c.env == env)
        {
            cred.key = "sk-alt-secret-123456".into();
            cred.base_url = "https://provider.invalid/v1".into();
        }
        state.api_key_override = "override-key".into();
        state.base_url_override = "https://override.invalid".into();
        state.disabled_providers = vec!["Groq".into(), "  groq  ".into(), "".into()];
        state.subagent_model = Some("sub-model".into());
        state.subagent_profile = SubagentProfile::Balanced;
        state.agent_behavior = AgentBehavior::Direct;
        state.max_steps = 30;
        state.max_turn_cost = 2.25;
        state.compact_pct = 70.0;
        state.use_agents_md = false;
        state.use_skill_md = true;
        state.disabled_tools = vec!["blood_run".into()];
        state.disabled_models = vec!["modelo-oculto-sintetico".into()];
        state.disabled_mcp_servers = vec!["mcp-uno".into()];
        state.disabled_plugins = vec!["plugin-uno".into()];
        state.mode = AutonomyMode::AutoApprove;
        state.agent_mode = AgentMode::Plan;
        state.sidebar_collapsed = false;

        let prefs = snapshot(&state);
        assert_eq!(prefs.active_model, alt_model);
        assert_eq!(prefs.providers.len(), state.provider_keys.len());
        assert_eq!(
            prefs.disabled_models,
            vec!["modelo-oculto-sintetico".to_string()]
        );
        assert_eq!(prefs.disabled_mcp_servers, vec!["mcp-uno".to_string()]);
        assert_eq!(prefs.disabled_plugins, vec!["plugin-uno".to_string()]);
        assert_eq!(
            prefs.disabled_providers,
            vec!["Groq".to_string()],
            "se guardan los proveedores desactivados saneados"
        );
        assert!(
            prefs.api_key_override.is_empty(),
            "el override de API key es solo de memoria y nunca se persiste"
        );
        assert!(
            prefs.base_url_override.is_empty(),
            "el override de base URL es solo de memoria y nunca se persiste"
        );
        assert_eq!(prefs.mode, Some(AutonomyMode::AutoApprove));
        assert_eq!(prefs.agent_mode, Some(AgentMode::Plan));

        let mut fresh = synthetic_state();
        apply(&mut fresh, &prefs, false);
        assert_eq!(fresh.model_id, prefs.active_model);
        assert!(
            fresh.api_key_override.is_empty(),
            "apply no restaura overrides desde preferencias"
        );
        assert!(fresh.base_url_override.is_empty());
        assert_eq!(fresh.disabled_providers, vec!["Groq".to_string()]);
        assert_eq!(fresh.subagent_model.as_deref(), Some("sub-model"));
        assert_eq!(fresh.subagent_profile, SubagentProfile::Balanced);
        assert_eq!(fresh.agent_behavior, AgentBehavior::Direct);
        assert_eq!(fresh.max_steps, 30);
        assert!((fresh.max_turn_cost - 2.25).abs() < 1e-9);
        assert!((fresh.compact_pct - 70.0).abs() < 1e-6);
        assert!(!fresh.use_agents_md);
        assert!(fresh.use_skill_md);
        assert_eq!(fresh.disabled_tools, vec!["blood_run".to_string()]);
        assert_eq!(
            fresh.disabled_models,
            vec!["modelo-oculto-sintetico".to_string()]
        );
        assert_eq!(fresh.disabled_mcp_servers, vec!["mcp-uno".to_string()]);
        assert_eq!(fresh.disabled_plugins, vec!["plugin-uno".to_string()]);
        assert_eq!(fresh.mode, AutonomyMode::AutoApprove);
        assert_eq!(fresh.agent_mode, AgentMode::Plan);
        assert!(!fresh.sidebar_collapsed);
        if let Some(env) = &alt_env {
            let cred = fresh
                .provider_keys
                .iter()
                .find(|c| &c.env == env)
                .expect("credencial del modelo alternativo");
            assert_eq!(cred.key, "sk-alt-secret-123456");
            assert_eq!(cred.base_url, "https://provider.invalid/v1");
        }

        // keep_cli_model respeta el modelo actual aunque las preferencias pidan otro.
        let mut keep = synthetic_state();
        let cli_model = keep.model_id.clone();
        let cli_spec = keep.models[0].clone();
        let mut prefs_other = prefs.clone();
        prefs_other.active_model = if cli_model == alt_model {
            "otro-modelo".to_string()
        } else {
            alt_model.clone()
        };
        // Asegura que el modelo CLI sigue teniendo proveedor activo para que
        // `keep_model_selection_valid` no lo sustituya por otro.
        let cli_provider_pos = prefs_other
            .providers
            .iter()
            .position(|p| p.env == cli_spec.key_env || p.label == cli_spec.provider_label);
        if let Some(pos) = cli_provider_pos {
            if let Some(entry) = prefs_other.providers.get_mut(pos) {
                entry.key = "sk-cli-secret-123456".into();
            }
        } else {
            prefs_other.providers.push(PersistedProvider {
                env: cli_spec.key_env.to_string(),
                label: cli_spec.provider_label.clone(),
                key: "sk-cli-secret-123456".into(),
                base_url: String::new(),
            });
        }
        apply(&mut keep, &prefs_other, true);
        assert_eq!(keep.model_id, cli_model);
    }

    #[test]
    fn apply_restaura_disabled_models_y_evita_activo_oculto() {
        let mut state = synthetic_state();
        let first = state.models[0].clone();
        let second = state.models[1].clone();
        let prefs = Preferences {
            active_model: first.id.clone(),
            disabled_models: vec![first.id.clone()],
            providers: vec![
                PersistedProvider {
                    env: first.key_env.to_string(),
                    label: first.provider_label.clone(),
                    key: "sk-test-first-123456".into(),
                    base_url: first.default_base_url.clone(),
                },
                PersistedProvider {
                    env: second.key_env.to_string(),
                    label: second.provider_label.clone(),
                    key: "sk-test-second-123456".into(),
                    base_url: second.default_base_url.clone(),
                },
            ],
            ..Preferences::default()
        };
        apply(&mut state, &prefs, false);
        assert_eq!(state.disabled_models, vec![first.id.clone()]);
        assert!(state.model_is_disabled(&first.id));
        assert!(
            state.model_id != first.id,
            "un modelo oculto no debe quedar como activo tras aplicar preferencias"
        );
        assert!(
            state
                .current_model()
                .is_some_and(|m| state.model_is_visible(m)),
            "el modelo activo resultante debe ser visible"
        );
        // El catálogo enviado al motor excluye el oculto y conserva los visibles.
        assert!(state.engine_models().iter().all(|m| m.id != first.id));
        assert!(state.engine_models().iter().any(|m| m.id == second.id));
        // El snapshot vuelve a capturar los modelos ocultos restaurados.
        assert_eq!(snapshot(&state).disabled_models, vec![first.id.clone()]);
    }

    #[test]
    fn overrides_de_endpoint_no_se_persisten_ni_se_restauran() {
        let mut state = synthetic_state();
        state.api_key_override = "sk-solo-memoria".into();
        state.base_url_override = "https://memoria.invalid/v1".into();
        let prefs = snapshot(&state);
        assert!(prefs.api_key_override.is_empty());
        assert!(prefs.base_url_override.is_empty());

        // Aunque un archivo antiguo traiga overrides, `apply` no los copia al estado.
        let legacy = Preferences {
            api_key_override: "sk-archivo".into(),
            base_url_override: "https://archivo.invalid/v1".into(),
            ..Preferences::default()
        };
        let mut fresh = synthetic_state();
        fresh.api_key_override = "sk-en-memoria".into();
        fresh.base_url_override = "https://actual.invalid/v1".into();
        apply(&mut fresh, &legacy, false);
        assert_eq!(fresh.api_key_override, "sk-en-memoria");
        assert_eq!(fresh.base_url_override, "https://actual.invalid/v1");
    }

    #[test]
    fn modo_forzado_por_cli_no_sobrescribe_la_preferencia_persistida() {
        // Preferencia guardada: Ask.
        let prefs_ask = Preferences {
            mode: Some(AutonomyMode::Ask),
            ..Preferences::default()
        };
        let mut state = synthetic_state();
        apply(&mut state, &prefs_ask, false);
        assert_eq!(state.mode, AutonomyMode::Ask);
        assert_eq!(state.persisted_mode, Some(AutonomyMode::Ask));

        // Sesión lanzada con --auto-approve: el estado efectivo es AutoApprove,
        // pero el snapshot conserva la preferencia Ask.
        state.mode = AutonomyMode::AutoApprove;
        state.mode_from_cli = true;
        assert_eq!(snapshot(&state).mode, Some(AutonomyMode::Ask));

        // Preferencia persistida None + modo CLI => snapshot None (no inventa Ask).
        state.persisted_mode = None;
        assert_eq!(snapshot(&state).mode, None);

        // El usuario cambia el modo en la UI: mode_from_cli=false y se persiste.
        state.mode_from_cli = false;
        state.persisted_mode = Some(AutonomyMode::AutoApprove);
        assert_eq!(snapshot(&state).mode, Some(AutonomyMode::AutoApprove));

        // Flujo completo: apply guarda persisted_mode aunque KITSUNE_MODE exista.
        let mut other = synthetic_state();
        apply(&mut other, &prefs_ask, false);
        other.mode = AutonomyMode::AutoApprove;
        other.mode_from_cli = true;
        let saved = snapshot(&other);
        assert_eq!(saved.mode, Some(AutonomyMode::Ask));
        let mut reloaded = synthetic_state();
        apply(&mut reloaded, &saved, false);
        assert_eq!(reloaded.mode, AutonomyMode::Ask);
        assert_eq!(reloaded.persisted_mode, Some(AutonomyMode::Ask));
    }

    #[test]
    fn disabled_providers_se_persiste_y_se_restaura_en_apply() {
        let mut state = synthetic_state();
        // ProviderKeys sintéticos: OpenAI tiene key de sesión en la fixture.
        for cred in state.provider_keys.iter_mut() {
            if cred.env == "OPENAI_API_KEY" {
                cred.key = "sk-openai-test-123456".into();
            }
        }
        let gpt = state
            .models
            .iter()
            .find(|m| m.key_env == "OPENAI_API_KEY")
            .cloned()
            .expect("modelo OpenAI en el catálogo");
        assert!(state.model_has_key(&gpt));
        state.set_provider_disabled("OPENAI_API_KEY", &gpt.provider_label, true);
        assert!(!state.model_has_key(&gpt));
        let prefs = snapshot(&state);
        assert_eq!(prefs.disabled_providers, vec!["OPENAI_API_KEY".to_string()]);

        let mut fresh = synthetic_state();
        for cred in fresh.provider_keys.iter_mut() {
            if cred.env == "OPENAI_API_KEY" {
                cred.key = "sk-openai-test-123456".into();
            }
        }
        apply(&mut fresh, &prefs, false);
        assert_eq!(fresh.disabled_providers, vec!["OPENAI_API_KEY".to_string()]);
        assert!(!fresh.model_has_key(&gpt));
        assert!(
            fresh
                .model_groups()
                .iter()
                .all(|(label, _)| label != &gpt.provider_label),
            "los modelos de un proveedor desactivado no quedan visibles"
        );

        // Reactivar borra la entrada persistida.
        fresh.set_provider_disabled("openai_api_key", "", false);
        assert!(fresh.disabled_providers.is_empty());
        assert!(snapshot(&fresh).disabled_providers.is_empty());
    }

    #[test]
    fn apply_aplica_clamps_de_limites() {
        let mut state = synthetic_state();
        let mut prefs = Preferences {
            max_steps: 1,
            max_turn_cost: 0.0,
            compact_pct: 5.0,
            ..Preferences::default()
        };
        apply(&mut state, &prefs, true);
        assert_eq!(state.max_steps, 2);
        assert_eq!(state.max_turn_cost, 0.0);
        assert!((state.compact_pct - 30.0).abs() < 1e-6);

        prefs.max_steps = 999;
        prefs.max_turn_cost = 9999.0;
        prefs.compact_pct = 99.0;
        apply(&mut state, &prefs, true);
        assert_eq!(state.max_steps, 64);
        assert!((state.max_turn_cost - 500.0).abs() < 1e-9);
        assert!((state.compact_pct - 95.0).abs() < 1e-6);

        prefs.max_steps = 0;
        prefs.max_turn_cost = 0.001;
        prefs.compact_pct = 0.0;
        apply(&mut state, &prefs, true);
        assert_eq!(state.max_steps, 2);
        assert!((state.max_turn_cost - 0.01).abs() < 1e-9);
        assert!((state.compact_pct - 30.0).abs() < 1e-6);
    }

    #[test]
    fn reasoning_effort_se_persiste_normaliza_y_json_antiguo_es_auto() {
        let dir = temp_dir("reasoning-effort");
        let path = preferences_path(&dir);

        // Snapshot copia el esfuerzo del estado y sobrevive al roundtrip.
        let mut state = synthetic_state();
        assert_eq!(state.reasoning_effort, "auto");
        state.reasoning_effort = "high".into();
        let prefs = snapshot(&state);
        assert_eq!(prefs.reasoning_effort, "high");
        save_preferences(&path, &prefs).unwrap();
        let loaded = load_preferences(&path).expect("preferencias cargadas");
        assert_eq!(loaded.reasoning_effort, "high");

        // `apply` restaura el valor normalizado.
        let mut fresh = synthetic_state();
        apply(&mut fresh, &loaded, false);
        assert_eq!(fresh.reasoning_effort, "high");

        // Mayúsculas/espacios se normalizan; vacío o desconocido → auto.
        let upper = Preferences {
            reasoning_effort: "  MEDIUM ".into(),
            ..Preferences::default()
        };
        apply(&mut fresh, &upper, false);
        assert_eq!(fresh.reasoning_effort, "medium");

        let blank = Preferences {
            reasoning_effort: "   ".into(),
            ..Preferences::default()
        };
        apply(&mut fresh, &blank, false);
        assert_eq!(fresh.reasoning_effort, "auto");

        let unknown = Preferences {
            reasoning_effort: "ultra".into(),
            ..Preferences::default()
        };
        apply(&mut fresh, &unknown, false);
        assert_eq!(fresh.reasoning_effort, "auto");

        // JSON antiguo sin el campo → auto por defecto; también vía apply.
        std::fs::write(&path, r#"{"active_model":"gpt-4o-mini"}"#).unwrap();
        let legacy = load_preferences(&path).expect("json antiguo");
        assert_eq!(legacy.reasoning_effort, "auto");
        let mut legacy_state = synthetic_state();
        legacy_state.reasoning_effort = "max".into();
        apply(&mut legacy_state, &legacy, false);
        assert_eq!(legacy_state.reasoning_effort, "auto");

        // El valor por defecto de Preferences también es auto.
        assert_eq!(Preferences::default().reasoning_effort, "auto");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn subagentes_auto_por_defecto() {
        use crate::agent::roles::SubagentProfile;
        let prefs = Preferences::default();
        assert!(
            prefs.subagent_model.is_none(),
            "el modelo de subagentes debe ser Auto (None) por defecto"
        );
        assert_eq!(
            prefs.subagent_profile,
            SubagentProfile::Fast,
            "el perfil automático por defecto es Rápido"
        );
        let mut state = synthetic_state();
        state.subagent_model = Some("modelo-manual".into());
        state.subagent_profile = SubagentProfile::Smart;
        apply(&mut state, &prefs, false);
        assert!(state.subagent_model.is_none());
        assert_eq!(state.subagent_profile, SubagentProfile::Fast);
    }
}
