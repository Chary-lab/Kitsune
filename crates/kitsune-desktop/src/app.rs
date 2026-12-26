//! AppView: vista raíz GPUI estilo OpenCode Desktop con cristal ahumado.
//! Barra superior glass unificada (menú `≡`, navegación, pestañas de sesión,
//! Inspector, telemetría compacta y controles de ventana), lienzo despejado sin
//! barra lateral fija, paleta de comandos `Ctrl+P`, autocompletado `/`, menú
//! flotante `≡` y vista dedicada de Ajustes (`Ctrl+,`).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use async_channel::{Receiver, Sender};
use gpui::{
    AnyElement, App, ClickEvent, Context, Entity, IntoElement, KeyBinding, ListAlignment,
    ListState, MouseButton, MouseDownEvent, ParentElement, Render, SharedString, Styled, Task,
    WeakEntity, Window, WindowControlArea, actions, div, prelude::*, px, rgba,
};
use gpui_component::input::{InputEvent, InputState, TextareaState};

use crate::agent::client::{CancelFlag, ChatRequest, LlmClient, StreamEvent};
use crate::agent::context::{Attachment, AttachmentKind, Message};
use crate::agent::discovery;
use crate::agent::events::{
    AgentEvent, AgentMode, ApprovalDecision, AutonomyMode, Command, ProviderCredential, RiskLevel,
};
use crate::agent::models::ModelSpec;
use crate::agent::roles::{AgentBehavior, SubagentProfile};
use crate::state::{AppState, Checkpoint, SettingsSection, UiMessage};
use crate::theme;
use crate::ui::command_palette::{
    self, PaletteCommand, SlashAction, SlashEntry, filtered_commands, filtered_slash_entries,
};
use crate::ui::icons::{self, IconName};
use crate::ui::{glass_modal, input_well, key_chip, specular_highlight, truncate_chars};

actions!(
    kitsune,
    [
        ToggleSidebar,
        NewSessionKey,
        CloseTabKey,
        NextTabKey,
        PrevTabKey,
        CompactKey,
        StopKey,
        ToggleInspector,
        ToggleSettings,
        TogglePalette,
        PaletteUp,
        PaletteDown,
        PaletteClose,
        MentionUp,
        MentionDown,
        ComposerTab,
        ComposerEscape
    ]
);

pub struct UiConfig {
    pub workspace: PathBuf,
    /// Directorio de estado global (`%USERPROFILE%\.kitsune` o `KITSUNE_HOME`).
    pub state_dir: PathBuf,
    /// Catálogo inicial de la UI: vacío en producción (los modelos llegan del
    /// descubrimiento de proveedores conectados); en tests puede ser sintético.
    pub models: Vec<ModelSpec>,
    pub selected_model: usize,
    /// El modelo se fijó explícitamente por CLI (`--model`/`KITSUNE_MODEL`).
    pub model_from_cli: bool,
    /// Modelo fijado por CLI/entorno (`--model`/`KITSUNE_MODEL`) para
    /// preferirlo cuando aparezca en el descubrimiento de proveedores.
    pub initial_model_id: Option<String>,
    pub mode: AutonomyMode,
    /// El modo se fijó explícitamente por CLI (`--auto-approve`/`KITSUNE_MODE`).
    pub mode_from_cli: bool,
    pub blood_summary: String,
    pub cmd_tx: Sender<Command>,
    pub evt_rx: Receiver<AgentEvent>,
    /// Runtime Tokio que mantiene vivo el motor mientras exista la vista.
    pub engine_rt: tokio::runtime::Runtime,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MenuAction {
    NewSession,
    Palette,
    Inspector,
    Compact,
    Settings,
    Quit,
}

pub struct AppView {
    pub state: AppState,
    pub input: Entity<TextareaState>,
    pub question_input: Entity<InputState>,
    pub workspace_input: Entity<InputState>,
    pub palette_input: Entity<InputState>,
    pub settings_search_input: Entity<InputState>,
    pub settings_models_search: Entity<InputState>,
    pub composer_model_search: Entity<InputState>,
    pub session_search_input: Entity<InputState>,
    pub session_rename_input: Entity<InputState>,
    pub inspector_quick_input: Entity<InputState>,
    pub rename_target: Option<usize>,
    pub settings_provider_key: Entity<InputState>,
    pub settings_provider_base: Entity<InputState>,
    pub settings_api_key: Entity<InputState>,
    pub settings_base_url: Entity<InputState>,
    pub settings_max_steps: Entity<InputState>,
    pub settings_max_cost: Entity<InputState>,
    pub settings_compact_pct: Entity<InputState>,
    pub cmd_tx: Sender<Command>,
    pub state_dir: PathBuf,
    pub input_focused: bool,
    pub workspace_text: String,
    pub list_state: ListState,
    pub weak_self: WeakEntity<AppView>,
    mention_generation: u64,
    inspector_quick_generation: u64,
    _pump_task: Task<()>,
    _subscriptions: Vec<gpui::Subscription>,
    _engine_rt: Option<tokio::runtime::Runtime>,
    /// Evita repetir el guardado en `Drop` si ya se encoló al cerrar.
    flushed_on_close: std::cell::Cell<bool>,
}

impl AppView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>, config: UiConfig) -> Self {
        let weak_self = cx.weak_entity();
        let workspace_text = config.workspace.display().to_string();
        let engine_rt = config.engine_rt;
        let models_for_state = config.models.clone();
        let mut state = AppState::new(
            config.workspace.clone(),
            models_for_state,
            config.selected_model,
            config.mode,
            config.blood_summary,
        );
        // Preferencias guardadas (modelo, proveedores, ajustes, modos…).
        let loaded_prefs = crate::preferences_store::load_preferences(
            &crate::preferences_store::preferences_path(&config.state_dir),
        );
        let had_prefs = loaded_prefs.is_some();
        if let Some(prefs) = loaded_prefs {
            crate::preferences_store::apply(&mut state, &prefs, config.model_from_cli);
        }
        // Guía de configuración inicial: aparece en instalaciones nuevas o cuando
        // existen preferencias antiguas sin `onboarding_completed`.
        if !had_prefs || !state.onboarding_completed {
            state.onboarding_open = true;
            state.onboarding_step = 0;
        }
        // Modelo fijado por CLI/entorno: se recuerda como preferido para que el
        // descubrimiento lo seleccione en cuanto aparezca visible.
        if config.model_from_cli
            && let Some(id) = config
                .initial_model_id
                .as_deref()
                .map(str::trim)
                .filter(|id| !id.is_empty())
        {
            state.preferred_model = Some(id.to_string());
        }
        // Aplicar la fuente de UI persistida al tema global (vacío = fuente del sistema).
        Self::apply_font_family_in_theme(&state.font_family, cx);
        // El modo fijado por CLI/entorno manda sobre las preferencias guardadas.
        if config.mode_from_cli {
            state.mode = config.mode;
            state.mode_from_cli = true;
        }
        let auto_approve_active = state.mode == AutonomyMode::AutoApprove;
        state.reload_custom_commands(&config.state_dir.join("commands"));
        // Restaurar sesiones guardadas como pestañas inactivas (la bienvenida sigue visible).
        let persisted =
            crate::session_store::load_sessions(&config.state_dir.join("sessions.json"));
        state.load_persisted_sessions(persisted);

        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("Pregunta lo que quieras, / para comandos, @ para contexto...")
                .auto_grow(2, 8)
                .submit_on_enter(true)
        });
        let question_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Escribe tu respuesta…"));
        let workspace_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("C:\\ruta\\al\\proyecto")
                .default_value(workspace_text.clone())
        });
        let palette_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Buscar comando o acción…"));
        let settings_search_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Buscar en Ajustes…"));
        let settings_models_search =
            cx.new(|cx| InputState::new(window, cx).placeholder("Buscar modelo o proveedor…"));
        let composer_model_search =
            cx.new(|cx| InputState::new(window, cx).placeholder("Buscar modelo o proveedor…"));
        let session_search_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Buscar sesiones…"));
        let session_rename_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Nuevo título…"));
        let inspector_quick_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Abrir archivo del workspace…"));
        let settings_provider_key = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Pega aquí la API key del proveedor…")
                .masked(true)
        });
        let settings_provider_base =
            cx.new(|cx| InputState::new(window, cx).placeholder("https://…/v1 (opcional)"));
        let settings_api_key = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("sk-… (opcional, solo en memoria)")
                .masked(true)
        });
        let settings_base_url = cx.new(|cx| {
            InputState::new(window, cx).placeholder("https://api.openai.com/v1 (opcional)")
        });
        let settings_max_steps = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("24")
                .default_value("24")
        });
        let settings_max_cost = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("1.50")
                .default_value("1.50")
        });
        let settings_compact_pct = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("75")
                .default_value("75")
        });

        let mut subscriptions = Vec::new();
        subscriptions.push(cx.subscribe_in(
            &input,
            window,
            |this: &mut AppView, _input: &Entity<TextareaState>, event: &InputEvent, window, cx| {
                match event {
                    InputEvent::PressEnter { shift, .. } => {
                        if !*shift {
                            if this.state.slash_open && !this.filtered_slash().is_empty() {
                                let idx = this.state.slash_index;
                                this.accept_slash_index(idx, window, cx);
                            } else if this.state.mention_open {
                                let idx = this.state.mention_index;
                                this.accept_mention_index(idx, window, cx);
                            } else {
                                this.submit(window, cx);
                            }
                        }
                    }
                    InputEvent::Focus => {
                        this.input_focused = true;
                        cx.notify();
                    }
                    InputEvent::Blur => {
                        this.input_focused = false;
                        cx.notify();
                    }
                    InputEvent::Change => {
                        this.on_input_change(cx);
                    }
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &workspace_input,
            window,
            |this: &mut AppView, _input: &Entity<InputState>, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { shift, .. } = event
                    && !*shift
                {
                    this.apply_workspace(window, cx);
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &palette_input,
            window,
            |this: &mut AppView, _input: &Entity<InputState>, event: &InputEvent, window, cx| {
                match event {
                    InputEvent::Change => {
                        let value = this.palette_input.read(cx).value().to_string();
                        this.state.palette_query = value;
                        this.state.palette_index = 0;
                        cx.notify();
                    }
                    InputEvent::PressEnter { shift: false, .. } => {
                        let commands = filtered_commands(&this.state.palette_query);
                        if !commands.is_empty() {
                            let idx = this.state.palette_index.min(commands.len() - 1);
                            let cmd = commands[idx];
                            this.execute_palette_command(cmd, window, cx);
                        }
                    }
                    _ => {}
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &settings_search_input,
            window,
            |this: &mut AppView, _input: &Entity<InputState>, event: &InputEvent, _window, cx| {
                if let InputEvent::Change = event {
                    let value = this.settings_search_input.read(cx).value().to_string();
                    this.state.settings_search = value;
                    cx.notify();
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &settings_models_search,
            window,
            |this: &mut AppView, _input: &Entity<InputState>, event: &InputEvent, _window, cx| {
                if let InputEvent::Change = event {
                    let value = this.settings_models_search.read(cx).value().to_string();
                    this.state.models_search = value;
                    cx.notify();
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &composer_model_search,
            window,
            |this: &mut AppView, _input: &Entity<InputState>, event: &InputEvent, window, cx| {
                match event {
                    InputEvent::Change => {
                        let value = this.composer_model_search.read(cx).value().to_string();
                        this.state.model_query = value;
                        cx.notify();
                    }
                    InputEvent::PressEnter { shift: false, .. } if this.state.model_menu_open => {
                        let first_id = this
                            .state
                            .model_groups_filtered(&this.state.model_query)
                            .into_iter()
                            .next()
                            .and_then(|(_, models)| models.first().map(|model| model.id.clone()));
                        if let Some(id) = first_id {
                            this.choose_model(&id, window, cx);
                        }
                    }
                    _ => {}
                }
            },
        ));

        subscriptions.push(cx.subscribe_in(
            &session_search_input,
            window,
            |this: &mut AppView, _input: &Entity<InputState>, event: &InputEvent, _window, cx| {
                if let InputEvent::Change = event {
                    let value = this.session_search_input.read(cx).value().to_string();
                    this.state.session_query = value;
                    cx.notify();
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &session_rename_input,
            window,
            |this: &mut AppView, _input: &Entity<InputState>, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { shift: false, .. } = event {
                    this.commit_rename_session(window, cx);
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &inspector_quick_input,
            window,
            |this: &mut AppView, _input: &Entity<InputState>, event: &InputEvent, window, cx| {
                match event {
                    InputEvent::Change => {
                        if this.state.inspector_quick_open {
                            let value = this.inspector_quick_input.read(cx).value().to_string();
                            this.set_inspector_quick_query(value, cx);
                        }
                    }
                    InputEvent::PressEnter { shift: false, .. } => {
                        let len = this.state.inspector_quick_results.len();
                        if len > 0 {
                            let idx = this.state.inspector_quick_index.min(len - 1);
                            this.open_inspector_quick_index(idx, window, cx);
                        }
                    }
                    _ => {}
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &question_input,
            window,
            |this: &mut AppView, _input: &Entity<InputState>, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { shift: false, .. } = event {
                    this.submit_question_answer(window, cx);
                }
            },
        ));

        let evt_rx = config.evt_rx;
        let weak_for_pump = weak_self.clone();
        let pump_task = cx.spawn(async move |_weak, cx| {
            loop {
                let first = match evt_rx.recv().await {
                    Ok(event) => event,
                    Err(_) => break,
                };
                let mut batch = Vec::with_capacity(16);
                batch.push(first);
                while batch.len() < 512 {
                    match evt_rx.try_recv() {
                        Ok(event) => batch.push(event),
                        Err(_) => break,
                    }
                }
                let updated = weak_for_pump.update(cx, |view, cx| {
                    view.apply_ui_events(batch, cx);
                });
                if updated.is_err() {
                    break;
                }
            }
        });

        let list_state = ListState::new(0usize, ListAlignment::Top, px(600.));
        // Auto-seguir el final del chat durante el streaming sin secuestrar el
        // scroll: si el usuario sube, se pausa y se reanuda al volver abajo.
        list_state.set_follow_mode(gpui::FollowMode::Tail);
        let workspace_for_git = config.workspace.clone();

        // Cierre nativo (Alt+F4 / botón del sistema): respeta "Mantener en
        // segundo plano" y hace flush de sesiones/preferencias una sola vez.
        let weak_close = weak_self.clone();
        window.on_window_should_close(cx, move |window, cx| {
            let keep = weak_close
                .read_with(cx, |view, _| view.state.keep_in_background)
                .unwrap_or(false);
            if keep {
                window.minimize_window();
                return false;
            }
            let _ = weak_close.update(cx, |view, _cx| {
                // Guardado no bloqueante: el hilo escritor vuelca el snapshot y
                // `main` espera el flush con timeout tras cerrarse la UI.
                view.persist_sessions();
                view.persist_preferences();
                view.flushed_on_close.set(true);
            });
            true
        });

        let mut this = Self {
            state,
            input: input.clone(),
            question_input,
            workspace_input,
            palette_input,
            settings_search_input,
            settings_models_search,
            composer_model_search,
            session_search_input,
            session_rename_input,
            inspector_quick_input,
            rename_target: None,
            settings_provider_key,
            settings_provider_base,
            settings_api_key,
            settings_base_url,
            settings_max_steps,
            settings_max_cost,
            settings_compact_pct,
            cmd_tx: config.cmd_tx,
            state_dir: config.state_dir,
            input_focused: true,
            workspace_text,
            list_state,
            weak_self,
            mention_generation: 0,
            inspector_quick_generation: 0,
            _pump_task: pump_task,
            _subscriptions: subscriptions,
            _engine_rt: Some(engine_rt),
            flushed_on_close: std::cell::Cell::new(false),
        };
        if auto_approve_active {
            this.state.push_notice(
                "⚠ Modo Auto-Approve activo: el agente editará archivos y ejecutará comandos sin pedir confirmación. Cambia a Ask en el composer si no lo deseas.",
                true,
            );
        }
        this.refresh_pending_proposals();
        input.update(cx, |state, cx| state.focus(window, cx));
        // Sincronizar preferencias/ajustes cargados con el motor antes de descubrir modelos.
        this.sync_initial_config_to_engine();
        this.refresh_git_branch_for(workspace_for_git, cx);
        // Descubrir automáticamente los modelos de los proveedores con key.
        this.discover_all_configured(cx, false);
        this.sync_list(true);
        this
    }

    /// Empuja al motor la configuración efectiva tras aplicar preferencias.
    fn sync_initial_config_to_engine(&self) {
        let state = &self.state;
        if !state.model_id.is_empty() {
            let _ = self.cmd_tx.try_send(Command::SetModel {
                model: state.model_id.clone(),
            });
        }
        let _ = self.cmd_tx.try_send(Command::SetReasoningEffort {
            effort: state.reasoning_effort.clone(),
        });
        let _ = self.cmd_tx.try_send(Command::SetFlywheelOptIn {
            enabled: state.flywheel_opt_in,
        });
        // Catálogo inicial: solo modelos visibles (proveedor activo y no ocultos).
        // Se envía siempre, incluso vacío, para limpiar catálogos obsoletos.
        let models = state.engine_models();
        let _ = self.cmd_tx.try_send(Command::SetModels {
            models,
            selected_model: state.model_id.clone(),
        });
        let _ = self.cmd_tx.try_send(Command::SetProviderKeys {
            creds: state.provider_keys.clone(),
        });
        let _ = self.cmd_tx.try_send(Command::SetDisabledProviders {
            providers: state.disabled_providers.clone(),
        });
        let _ = self.cmd_tx.try_send(Command::SetRuntimeConfig {
            api_key: state.api_key_override.clone(),
            base_url: state.base_url_override.clone(),
            max_steps: state.max_steps,
            max_turn_cost: state.max_turn_cost,
            compact_pct: state.compact_pct,
        });
        let _ = self.cmd_tx.try_send(Command::SetSubagentModel {
            model: state.subagent_model.clone(),
        });
        let _ = self.cmd_tx.try_send(Command::SetSubagentProfile {
            profile: state.subagent_profile,
        });
        let _ = self.cmd_tx.try_send(Command::SetAgentBehavior {
            behavior: state.agent_behavior,
        });
        let _ = self.cmd_tx.try_send(Command::SetExtensions {
            agents_md: state.use_agents_md,
            skill_md: state.use_skill_md,
            disabled_tools: state.disabled_tools.clone(),
        });
        let _ = self.cmd_tx.try_send(Command::SetMode { mode: state.mode });
        let _ = self.cmd_tx.try_send(Command::SetAgentMode {
            mode: state.agent_mode,
        });
        // La confianza del workspace debe llegar antes de `SetMcpConfig` para que
        // el refresco MCP sepa si puede cargar `.kitsune/mcp.json` y plugins.
        let _ = self.cmd_tx.try_send(Command::SetWorkspaceTrust {
            trusted: state.workspace_trusted,
        });
        // Preferencias restauradas de MCP y plugins al arrancar el motor.
        self.send_mcp_config();
        // Si el modelo activo es Kitsune Power, instala Kitsune 0.8B en segundo plano.
        self.warm_local_if_selected();
    }

    /// Empuja al motor la configuración MCP/plugins efectiva (servidores y
    /// herramientas MCP deshabilitadas, plugins deshabilitados).
    fn send_mcp_config(&self) {
        let _ = self.cmd_tx.try_send(Command::SetMcpConfig {
            disabled_servers: self.state.disabled_mcp_servers.clone(),
            disabled_tools: self.state.disabled_tools.clone(),
            disabled_plugins: self.state.disabled_plugins.clone(),
        });
    }

    /// Persiste las preferencias actuales en `<state_dir>/preferences.json`.
    fn persist_preferences(&self) {
        let prefs = crate::preferences_store::snapshot(&self.state);
        if let Err(e) = crate::preferences_store::save_preferences(
            &crate::preferences_store::preferences_path(&self.state_dir),
            &prefs,
        ) {
            eprintln!("No se pudieron guardar preferencias: {e}");
        }
    }

    // ------------------------------------------------------------------
    // Guía de configuración inicial (4 pasos)
    // ------------------------------------------------------------------

    const ONBOARDING_LAST_STEP: u8 = 3;

    /// Avanza al siguiente paso del asistente; en el último paso lo finaliza.
    pub fn onboarding_next(&mut self, cx: &mut Context<Self>) {
        if self.state.onboarding_step >= Self::ONBOARDING_LAST_STEP {
            self.onboarding_finish(cx);
            return;
        }
        self.state.onboarding_step = self
            .state
            .onboarding_step
            .saturating_add(1)
            .min(Self::ONBOARDING_LAST_STEP);
        self.maybe_auto_probe_onboarding(cx);
        cx.notify();
    }

    /// Retrocede un paso del asistente si no está en el primero.
    pub fn onboarding_back(&mut self, cx: &mut Context<Self>) {
        if self.state.onboarding_step > 0 {
            self.state.onboarding_step -= 1;
            self.maybe_auto_probe_onboarding(cx);
            cx.notify();
        }
    }

    /// Cierra y persiste la guía como completada. Si aún no hay modelo activo,
    /// deja un aviso no bloqueante para recordar dónde conectar el proveedor.
    pub fn onboarding_finish(&mut self, cx: &mut Context<Self>) {
        if self.apply_best_default_model_if_unpicked() {
            self.send_models_to_engine();
        }
        self.state.onboarding_completed = true;
        self.state.onboarding_open = false;
        self.state.onboarding_step = 0;
        self.state.settings_open = false;
        self.persist_preferences();
        if !self.state.current_model_is_active() {
            self.state.push_notice(
                "Puedes conectar un proveedor más tarde en Ajustes → Proveedores.",
                false,
            );
            self.sync_list(true);
        }
        cx.notify();
    }

    /// Omite la guía: la marca como completada para no volver a mostrarla y la
    /// cierra sin avisos adicionales.
    pub fn onboarding_skip(&mut self, cx: &mut Context<Self>) {
        if self.apply_best_default_model_if_unpicked() {
            self.send_models_to_engine();
        }
        self.state.onboarding_completed = true;
        self.state.onboarding_open = false;
        self.state.onboarding_step = 0;
        self.state.settings_open = false;
        self.persist_preferences();
        cx.notify();
    }

    /// Reabre la guía de configuración (Ajustes → Apariencia). No reinicia el
    /// flag de completada hasta que el usuario la finalice u omita.
    pub fn open_onboarding(&mut self, cx: &mut Context<Self>) {
        self.state.onboarding_open = true;
        self.state.onboarding_step = 0;
        self.state.onboarding_probe_started = false;
        self.state.settings_open = false;
        cx.notify();
    }

    /// Aplica la familia tipográfica de la UI al tema global de gpui-component.
    /// Vacío o solo espacios equivale a `.SystemUIFont` (fuente del sistema).
    fn apply_font_family_in_theme(family: &str, cx: &mut App) {
        let trimmed = family.trim();
        let target = if trimmed.is_empty() {
            ".SystemUIFont"
        } else {
            trimmed
        };
        gpui_component::Theme::update(cx, |theme| {
            theme.font_family = target.to_string().into();
        });
    }

    /// Cambia la fuente de la UI en caliente desde Ajustes → Apariencia:
    /// actualiza el estado, aplica el tema global y persiste la preferencia.
    pub fn set_font_family(&mut self, family: &str, cx: &mut Context<Self>) {
        let family = family.trim().to_string();
        self.state.font_family = family.clone();
        Self::apply_font_family_in_theme(&family, cx);
        self.persist_preferences();
        cx.notify();
    }

    // ------------------------------------------------------------------
    // Descubrimiento dinámico de modelos por proveedor
    // ------------------------------------------------------------------

    /// Envía el catálogo actualizado (con modelos descubiertos) al motor, solo
    /// con los modelos visibles (proveedor activo y no ocultos). Se envía
    /// siempre, incluso vacío, para que el motor limpie catálogos obsoletos.
    fn send_models_to_engine(&self) {
        let models = self.state.engine_models();
        let _ = self.cmd_tx.try_send(Command::SetModels {
            models,
            selected_model: self.state.model_id.clone(),
        });
        self.warm_local_if_selected();
    }

    /// Si el modelo activo es Kitsune Power (Kitsune 0.8B), lanza su instalación
    /// silenciosa en segundo plano (descarga + carga) sin esperar a que el usuario envíe.
    fn warm_local_if_selected(&self) {
        if self.state.local_free_active() {
            let _ = self.cmd_tx.try_send(Command::WarmLocalModel);
        }
    }

    /// Lanza la consulta `GET /models` de un proveedor en segundo plano.
    pub fn start_model_discovery(
        &mut self,
        cred: ProviderCredential,
        cx: &mut Context<Self>,
        notify_missing: bool,
    ) {
        if self.state.provider_is_disabled(&cred.env, &cred.label) {
            self.state.clear_provider_discovery(&cred.env, &cred.label);
            if notify_missing {
                self.state.push_notice(
                    format!(
                        "Proveedor {} desactivado; reconéctalo para descubrir modelos.",
                        cred.label
                    ),
                    true,
                );
                self.sync_list(true);
            }
            self.revalidate_active_selections();
            cx.notify();
            return;
        }
        if !discovery::can_discover(&cred) {
            self.state.clear_provider_discovery(&cred.env, &cred.label);
            if notify_missing {
                self.state.push_notice(
                    format!(
                        "Sin API key para {}: guarda una key en Ajustes → Proveedores o exporta {}.",
                        cred.label, cred.env
                    ),
                    true,
                );
                self.sync_list(true);
            }
            self.revalidate_active_selections();
            cx.notify();
            return;
        }
        self.state.begin_provider_discovery(&cred.env);
        let env = cred.env.clone();
        let label = cred.label.clone();
        let state_dir = self.state_dir.clone();
        let (tx, rx) = async_channel::bounded::<Result<Vec<ModelSpec>, String>>(1);
        if let Some(rt) = self._engine_rt.as_ref() {
            rt.handle().spawn(async move {
                let cache =
                    crate::agent::models_dev_cache::ModelsDevCache::load_or_refresh(&state_dir)
                        .await;
                let res = discovery::fetch_provider_models_with_cache(&cred, &cache).await;
                let _ = tx.send(res).await;
            });
        }
        let weak = self.weak_self.clone();
        cx.spawn(async move |_weak, cx| {
            if let Ok(result) = rx.recv().await {
                let _ = weak.update(cx, |view, cx| {
                    if view.state.provider_is_disabled(&env, &label) {
                        cx.notify();
                        return;
                    }
                    let count = result.as_ref().map(|m| m.len()).unwrap_or(0);
                    let err_text = result.as_ref().err().cloned();
                    let prev_model = view.state.model_id.clone();
                    let changed = view.state.apply_discovery_result(&env, &label, result);
                    let selection_changed = view.state.model_id != prev_model;
                    if changed || err_text.is_some() {
                        view.send_models_to_engine();
                    }
                    if selection_changed {
                        view.persist_preferences();
                    }
                    if let Some(err) = err_text {
                        view.state.push_notice(err, true);
                        view.sync_list(true);
                    } else if changed {
                        view.state.push_notice(
                            format!("Modelos actualizados para {label}: {count} disponibles."),
                            false,
                        );
                        view.sync_list(true);
                    }
                    view.maybe_auto_probe_onboarding(cx);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Descubre modelos de todos los proveedores configurados. Con
    /// `notify_missing` avisa también de los que no tienen key (botón manual).
    pub fn discover_all_configured(&mut self, cx: &mut Context<Self>, notify_missing: bool) {
        let creds = self.state.provider_keys.clone();
        let mut started = false;
        for cred in creds {
            // Los proveedores desactivados se ignoran por completo (ni su
            // variable de entorno ni su catálogo público se consultan).
            if self.state.provider_is_disabled(&cred.env, &cred.label) {
                continue;
            }
            // Automático (arranque): solo proveedores con key efectiva.
            // Manual (botón): también los que tienen catálogo público.
            let has_key = discovery::effective_key(&cred).is_some();
            let manual_public = notify_missing && discovery::can_discover(&cred);
            if has_key || manual_public {
                self.start_model_discovery(cred, cx, false);
                started = true;
            }
        }
        if notify_missing && !started {
            self.state.push_notice(
                "No hay API keys configuradas (ni catálogos públicos) para descubrir modelos.",
                false,
            );
            self.sync_list(true);
            cx.notify();
        }
    }

    /// Botón “Actualizar modelos” en Ajustes.
    pub fn refresh_models(&mut self, cx: &mut Context<Self>) {
        self.state.push_notice(
            "Consultando modelos disponibles en los proveedores configurados…",
            false,
        );
        self.sync_list(true);
        self.discover_all_configured(cx, true);
        cx.notify();
    }

    /// Reconsulta los modelos del proveedor seleccionado en Ajustes → Proveedores.
    pub fn discover_selected_provider(&mut self, cx: &mut Context<Self>) {
        let Some(cred) = self
            .state
            .provider_keys
            .get(self.state.provider_editing)
            .cloned()
        else {
            return;
        };
        if self.state.provider_is_disabled(&cred.env, &cred.label) {
            self.state.push_notice(
                format!(
                    "Proveedor {} desactivado; reconéctalo para descubrir modelos.",
                    cred.label
                ),
                true,
            );
            self.sync_list(true);
            cx.notify();
            return;
        }
        self.commit_provider_draft(cx);
        let cred = self
            .state
            .provider_keys
            .get(self.state.provider_editing)
            .cloned()
            .unwrap_or(cred);
        self.start_model_discovery(cred, cx, true);
        cx.notify();
    }

    // ------------------------------------------------------------------
    // Prueba de salud de modelos (ping mínimo y ocultado de fallidos)
    // ------------------------------------------------------------------

    /// En la guía de configuración (paso 2, proveedor) lanza una única prueba
    /// automática de los modelos visibles en cuanto exista al menos uno.
    fn maybe_auto_probe_onboarding(&mut self, cx: &mut Context<Self>) {
        if self.state.onboarding_open
            && self.state.onboarding_step == 2
            && !self.state.model_probe_running
            && !self.state.onboarding_probe_started
            && self.state.visible_model_count() > 0
        {
            self.state.onboarding_probe_started = true;
            self.probe_available_models(cx);
        }
    }

    /// Prueba real de salud de cada modelo visible: envía un ping mínimo (hasta
    /// 6 en paralelo, 10 s por modelo) y oculta automáticamente los que fallan
    /// sin borrarlos. Si ninguno responde no oculta nada para no vaciar el
    /// selector. Los ocultos se reactivan en Ajustes → Modelos → Mostrar ocultos.
    pub fn probe_available_models(&mut self, cx: &mut Context<Self>) {
        if self.state.model_probe_running {
            return;
        }
        let models: Vec<ModelSpec> = self.state.engine_models();
        if models.is_empty() {
            self.state.push_notice(
                "No hay modelos visibles para probar. Conecta un proveedor o descubre modelos primero.",
                true,
            );
            self.sync_list(true);
            cx.notify();
            return;
        }
        let total = models.len() as u32;
        let creds = self.state.provider_keys.clone();
        let api_key_override = self.state.api_key_override.clone();
        let base_url_override = self.state.base_url_override.clone();
        self.state.model_probe_running = true;
        self.state.model_probe_total = total;
        self.state.model_probe_done = 0;
        self.state.model_probe_ok = 0;
        self.state.model_probe_hidden = 0;
        self.state.model_probe_error = None;
        self.state.model_probe_working.clear();
        self.sync_list(true);
        cx.notify();

        // En la guía el primer modelo que responda se fija como predeterminado
        // provisional de inmediato (si el usuario no ha elegido uno); al
        // terminar la prueba se sustituye por el mejor que funcione.
        let auto_select_first_ok =
            self.state.onboarding_open && !self.state.onboarding_user_picked_model;
        let (tx, rx) = async_channel::unbounded::<(String, Result<(), String>)>();
        if let Some(rt) = self._engine_rt.as_ref() {
            rt.handle().spawn(async move {
                use futures::StreamExt;
                let client = match LlmClient::new() {
                    Ok(client) => client,
                    Err(err) => {
                        let msg = err.to_string();
                        for spec in &models {
                            let _ = tx.send((spec.id.clone(), Err(msg.clone()))).await;
                        }
                        return;
                    }
                };
                let pending = futures::stream::iter(models.into_iter().enumerate())
                    .map(move |(index, spec)| {
                        let client = client.clone();
                        let creds = creds.clone();
                        let api_key_override = api_key_override.clone();
                        let base_url_override = base_url_override.clone();
                        let tx = tx.clone();
                        async move {
                            let result = probe_single_model(
                                &client,
                                &spec,
                                index,
                                &creds,
                                &api_key_override,
                                &base_url_override,
                            )
                            .await;
                            let _ = tx.send((spec.id.clone(), result)).await;
                        }
                    })
                    .buffer_unordered(6);
                pending.for_each(|_| async {}).await;
            });
        }

        let weak = self.weak_self.clone();
        cx.spawn(async move |_weak, cx| {
            let mut failures: Vec<(String, String)> = Vec::new();
            let mut ok_ids: Vec<String> = Vec::new();
            let mut done: u32 = 0;
            let mut ok: u32 = 0;
            while let Ok((id, result)) = rx.recv().await {
                done = done.saturating_add(1);
                let just_ok = match result {
                    Ok(()) => {
                        ok = ok.saturating_add(1);
                        ok_ids.push(id.clone());
                        Some(id)
                    }
                    Err(err) => {
                        failures.push((id, err));
                        None
                    }
                };
                let first_ok = if auto_select_first_ok && ok == 1 {
                    just_ok.clone()
                } else {
                    None
                };
                if weak
                    .update(cx, |view, cx| {
                        view.state.model_probe_done = done.min(total);
                        view.state.model_probe_ok = ok.min(total);
                        if let Some(id_ok) = &just_ok {
                            if !view
                                .state
                                .model_probe_working
                                .iter()
                                .any(|seen| seen == id_ok)
                            {
                                view.state.model_probe_working.push(id_ok.clone());
                            }
                            if let Some(first) = &first_ok
                                && view.state.model_id != *first
                            {
                                view.state.select_model_local(first);
                                let _ = view.cmd_tx.try_send(Command::SetModel {
                                    model: first.clone(),
                                });
                                view.warm_local_if_selected();
                            }
                        }
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
            let _ = weak.update(cx, move |view, cx| {
                view.finish_model_probe(failures, ok_ids, total, cx);
            });
        })
        .detach();
    }

    /// Aplica el resultado final de la prueba: si al menos un modelo respondió,
    /// oculta los fallidos, persiste preferencias, resincroniza el motor y avisa.
    /// Si ninguno respondió conserva todos los modelos visibles y reporta error.
    fn finish_model_probe(
        &mut self,
        failures: Vec<(String, String)>,
        ok_ids: Vec<String>,
        total: u32,
        cx: &mut Context<Self>,
    ) {
        let ok = ok_ids.len() as u32;
        self.state.model_probe_running = false;
        self.state.model_probe_done = total;
        self.state.model_probe_ok = ok;
        self.state.model_probe_working = ok_ids;
        let first_error = failures
            .iter()
            .map(|(_, err)| err.trim())
            .find(|err| !err.is_empty())
            .map(|err| truncate_chars(err, 160));

        if ok == 0 {
            self.state.model_probe_hidden = 0;
            self.state.model_probe_error = Some(
                first_error
                    .filter(|err| !err.is_empty())
                    .unwrap_or_else(|| "Ningún modelo respondió".to_string()),
            );
            self.state.push_notice(
                "La prueba de modelos falló: ninguno respondió (revisa API key/conexión).",
                true,
            );
            self.sync_list(true);
            cx.notify();
            return;
        }

        let failed_ids: Vec<String> = failures.iter().map(|(id, _)| id.clone()).collect();
        let hidden = self.state.hide_failed_probe_models(&failed_ids);
        self.state.model_probe_hidden = hidden as u32;
        self.state.model_probe_error = first_error;

        self.state.keep_model_selection_valid();
        // Si el usuario no eligió modelo en la guía, se queda con el mejor de
        // los que respondieron (no simplemente el primero del catálogo).
        let _ = self.apply_best_default_model_if_unpicked();
        self.persist_preferences();
        self.send_models_to_engine();
        self.revalidate_active_selections();

        let notice = if hidden > 0 {
            format!(
                "Prueba de modelos: {ok}/{total} respondieron; {hidden} ocultado(s) por no responder. Reactívalos en Ajustes → Modelos → Mostrar ocultos."
            )
        } else if failures.is_empty() {
            format!("Prueba de modelos: {ok}/{total} respondieron correctamente.")
        } else {
            format!(
                "Prueba de modelos: {ok}/{total} respondieron; {} falló pero se mantiene visible.",
                failures.len()
            )
        };
        self.state.push_notice(notice, false);
        self.sync_list(true);
        cx.notify();
    }

    // ------------------------------------------------------------------
    // Git branch (fuera del hilo gráfico)
    // ------------------------------------------------------------------

    fn refresh_git_branch_for(&self, workspace: PathBuf, cx: &mut Context<Self>) {
        let weak = self.weak_self.clone();
        let (tx, rx) = async_channel::bounded::<Option<String>>(1);
        std::thread::spawn(move || {
            let _ = tx.send_blocking(detect_git_branch(&workspace));
        });
        cx.spawn(async move |_weak, cx| {
            if let Ok(branch) = rx.recv().await {
                let _ = weak.update(cx, |view, cx| {
                    view.state.git_branch = branch;
                    cx.notify();
                });
            }
        })
        .detach();
    }

    // ------------------------------------------------------------------
    // Eventos del motor
    // ------------------------------------------------------------------

    /// Aplica un lote de eventos del motor y consolida el trabajo de UI:
    /// una sola medición de lista, una sola persistencia de sesiones (en segundo
    /// plano) y una sola notificación por lote. Los eventos que no tocan los
    /// mensajes (ver `event_affects_message_list`) no remiden la lista.
    pub fn apply_ui_events(
        &mut self,
        events: impl IntoIterator<Item = AgentEvent>,
        cx: &mut Context<Self>,
    ) {
        let mut count_changed = false;
        let mut persist = false;
        let mut workspace_changed = false;
        let mut needs_list_sync = false;
        for event in events {
            if event_affects_message_list(&event) {
                needs_list_sync = true;
            }
            if matches!(&event, AgentEvent::WorkspaceChanged { .. }) {
                // Cambiar de workspace no reescribe sessions.json: las pestañas
                // guardadas del workspace anterior se conservan tal cual.
                workspace_changed = true;
            } else if matches!(&event, AgentEvent::TurnFinished { .. }) {
                persist = true;
            }
            if self.state.apply_event(event) {
                count_changed = true;
            }
        }
        if needs_list_sync || count_changed {
            self.sync_list(count_changed);
        }
        if persist {
            self.persist_sessions();
        }
        if workspace_changed {
            // El workspace activo cambió (p. ej. ruta normalizada por el motor):
            // recalcular su confianza y notificarla al motor antes de recargar MCP.
            self.state.workspace_trusted = self.state.is_workspace_trusted();
            let _ = self.cmd_tx.try_send(Command::SetWorkspaceTrust {
                trusted: self.state.workspace_trusted,
            });
            self.reset_inspector_quick_fields();
            self.state
                .reload_custom_commands(&self.state_dir.join("commands"));
            self.refresh_pending_proposals();
            let ws = self.state.workspace.clone();
            self.refresh_git_branch_for(ws, cx);
        }
        cx.notify();
    }

    /// Encola el guardado de las pestañas con conversación en
    /// `<state_dir>/sessions.json`. El snapshot se exporta en el hilo de UI (el
    /// estado es propiedad de la UI) y la serialización JSON + escritura atómica
    /// se delegan al hilo escritor en segundo plano (coalescente, último gana).
    fn persist_sessions(&self) {
        crate::session_store::save_sessions_background(
            self.state_dir.join("sessions.json"),
            self.state.export_sessions(),
        );
    }

    /// Cierra la ventana o la minimiza a la barra de tareas según la preferencia
    /// "Mantener en segundo plano al cerrar". El guardado se encola en el hilo
    /// escritor (no bloquea el cierre); `main` espera el flush con timeout.
    fn close_or_background(&mut self, window: &mut Window) {
        if self.state.keep_in_background {
            window.minimize_window();
            return;
        }
        self.persist_sessions();
        self.persist_preferences();
        self.flushed_on_close.set(true);
        window.remove_window();
    }

    /// Alterna "Mantener en segundo plano al cerrar" (Ajustes → Apariencia).
    pub fn toggle_keep_in_background(&mut self, cx: &mut Context<Self>) {
        self.state.keep_in_background = !self.state.keep_in_background;
        let msg = if self.state.keep_in_background {
            "Kitsune se mantendrá en segundo plano al cerrar (minimizado en la barra de tareas). Usa ≡ → Salir para cerrar del todo."
        } else {
            "Al cerrar la ventana, Kitsune se cerrará por completo."
        };
        self.state.push_notice(msg, false);
        self.persist_preferences();
        self.sync_list(true);
        cx.notify();
    }

    /// Alterna el envío anónimo de mejoras del Data Flywheel (Ajustes → Preferencias).
    pub fn toggle_flywheel_opt_in(&mut self, cx: &mut Context<Self>) {
        self.state.flywheel_opt_in = !self.state.flywheel_opt_in;
        let enabled = self.state.flywheel_opt_in;
        let _ = self.cmd_tx.try_send(Command::SetFlywheelOptIn { enabled });
        let msg = if enabled {
            "Envío anónimo de mejoras activado: solo trayectorias verificadas y sanitizadas (sin rutas ni claves)."
        } else {
            "Envío anónimo de mejoras desactivado: no se enviará ninguna trayectoria."
        };
        self.state.push_notice(msg, false);
        self.persist_preferences();
        self.sync_list(true);
        cx.notify();
    }

    /// Muestra u oculta el bloque de razonamiento del chat (Ajustes → Apariencia).
    pub fn toggle_show_reasoning(&mut self, cx: &mut Context<Self>) {
        self.state.show_reasoning = !self.state.show_reasoning;
        self.persist_preferences();
        self.sync_list(false);
        cx.notify();
    }

    fn sync_list(&mut self, count_changed: bool) {
        let len = self.state.messages.len();
        let count_changed = count_changed || self.list_state.item_count() != len;
        if count_changed {
            self.list_state.reset(len);
            if len > 0 {
                // Un mensaje nuevo reanuda el seguimiento del final; durante el
                // streaming, FollowMode::Tail crece con el último ítem solo si el
                // usuario sigue pegado al fondo.
                self.list_state.set_follow_mode(gpui::FollowMode::Tail);
            }
        } else if len > 0 {
            let start = len.saturating_sub(2);
            self.list_state.remeasure_items(start..len);
        }
        self.workspace_text = self.state.workspace.display().to_string();
    }

    pub fn focus_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |state, cx| state.focus(window, cx));
        self.input_focused = true;
    }

    // ------------------------------------------------------------------
    // Paleta Ctrl+P / menú ≡ / slash
    // ------------------------------------------------------------------

    pub fn toggle_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.palette_open {
            self.close_palette(window, cx);
            return;
        }
        self.state.palette_open = true;
        self.state.menu_open = false;
        self.state.model_menu_open = false;
        self.state.mention_open = false;
        self.state.context_panel_open = false;
        self.state.slash_open = false;
        self.state.palette_query.clear();
        self.state.palette_index = 0;
        self.palette_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.palette_input.update(cx, |s, cx| s.focus(window, cx));
        cx.notify();
    }

    pub fn close_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        command_palette::close_palette(self, window, cx);
    }

    fn palette_move(&mut self, delta: i32, cx: &mut Context<Self>) {
        if !self.state.palette_open {
            return;
        }
        let len = filtered_commands(&self.state.palette_query).len();
        if len == 0 {
            return;
        }
        let next = (self.state.palette_index as i32 + delta).rem_euclid(len as i32);
        self.state.palette_index = next as usize;
        cx.notify();
    }

    pub fn execute_palette_command(
        &mut self,
        cmd: PaletteCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.palette_open = false;
        self.state.palette_query.clear();
        self.state.palette_index = 0;
        match cmd {
            PaletteCommand::NewSession => {
                self.new_session(window, cx);
                return;
            }
            PaletteCommand::ToggleAgentMode => self.toggle_agent_mode(cx),
            PaletteCommand::ChangeModel => {
                self.state.model_query.clear();
                self.composer_model_search
                    .update(cx, |s, cx| s.set_value("", window, cx));
                self.state.model_menu_open = true;
                self.close_slash();
                self.state.mention_open = false;
                self.state.context_panel_open = false;
                // El foco debe ir al buscador del popover, no al composer.
                self.composer_model_search
                    .update(cx, |s, cx| s.focus(window, cx));
                cx.notify();
                return;
            }
            PaletteCommand::Compact => self.request_compact(cx),
            PaletteCommand::VerifyBlood | PaletteCommand::MapRepo => {
                let plan = self.state.agent_mode.is_plan();
                if let Some(prompt) = cmd.prompt(plan) {
                    self.apply_quick_action(prompt, window, cx);
                } else if cmd == PaletteCommand::VerifyBlood && plan {
                    self.state.push_notice(
                        "El modo PLAN es solo lectura: cambia a BUILD (Tab) para ejecutar blood_verify.",
                        false,
                    );
                    self.sync_list(true);
                    self.focus_composer(window, cx);
                    cx.notify();
                    return;
                }
            }
            PaletteCommand::Inspector => {
                self.toggle_inspector();
            }
            PaletteCommand::Settings => {
                self.toggle_settings(window, cx);
                if self.state.settings_open {
                    return;
                }
            }
        }
        if !self.state.settings_open {
            self.focus_composer(window, cx);
        }
        cx.notify();
    }

    pub fn toggle_menu(&mut self, cx: &mut Context<Self>) {
        self.state.menu_open = !self.state.menu_open;
        if self.state.menu_open {
            self.state.palette_open = false;
            self.state.model_menu_open = false;
            self.state.mention_open = false;
            self.state.context_panel_open = false;
            self.state.slash_open = false;
        }
        cx.notify();
    }

    /// Abre/cierra el panel desplegable de contexto (anillo de la topbar).
    pub fn toggle_context_panel(&mut self, cx: &mut Context<Self>) {
        let open = !self.state.context_panel_open;
        self.state.context_panel_open = open;
        if open {
            self.state.menu_open = false;
            self.state.palette_open = false;
            self.state.model_menu_open = false;
            self.state.mention_open = false;
            self.close_slash();
            self.state.workspace_editor_open = false;
        }
        cx.notify();
    }

    fn execute_menu_action(
        &mut self,
        action: MenuAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.menu_open = false;
        match action {
            MenuAction::NewSession => self.new_session(window, cx),
            MenuAction::Palette => self.toggle_palette(window, cx),
            MenuAction::Inspector => {
                self.toggle_inspector();
                self.focus_composer(window, cx);
                cx.notify();
            }
            MenuAction::Compact => self.request_compact(cx),
            MenuAction::Settings => self.toggle_settings(window, cx),
            MenuAction::Quit => {
                self.persist_sessions();
                self.persist_preferences();
                self.flushed_on_close.set(true);
                window.remove_window();
            }
        }
    }

    fn filtered_slash(&self) -> Vec<SlashEntry> {
        let skills = crate::skills::load_skills(&self.state.workspace, &self.state_dir);
        filtered_slash_entries(
            &self.state.slash_query,
            &self.state.custom_commands,
            &skills,
        )
    }

    fn close_slash(&mut self) {
        self.state.slash_open = false;
        self.state.slash_query.clear();
        self.state.slash_index = 0;
    }

    pub fn accept_slash_index(&mut self, idx: usize, window: &mut Window, cx: &mut Context<Self>) {
        let entries = self.filtered_slash();
        let Some(entry) = entries
            .get(idx.min(entries.len().saturating_sub(1)))
            .cloned()
        else {
            return;
        };
        match entry.action {
            SlashAction::Builtin(cmd) => {
                self.input
                    .update(cx, |state, cx| state.set_value("", window, cx));
                self.close_slash();
                self.state.mention_open = false;
                self.state.model_menu_open = false;
                self.execute_palette_command(cmd, window, cx);
            }
            SlashAction::Custom(name) => {
                // Rellena `/<nombre> ` para que el usuario añada argumentos y pulse Enter.
                self.input.update(cx, |state, cx| {
                    state.set_value(format!("/{name} "), window, cx);
                });
                self.close_slash();
                self.state.mention_open = false;
                self.focus_composer(window, cx);
                cx.notify();
            }
            SlashAction::Skill(name) => {
                // Rellena `/skill <nombre> `; el usuario puede añadir contexto y pulsar Enter.
                self.input.update(cx, |state, cx| {
                    state.set_value(format!("/skill {name} "), window, cx);
                });
                self.close_slash();
                self.state.mention_open = false;
                self.state.model_menu_open = false;
                self.focus_composer(window, cx);
                cx.notify();
            }
            SlashAction::SkillList => {
                // `/skills`: limpia el composer y muestra la lista de skills en el aviso.
                self.input
                    .update(cx, |state, cx| state.set_value("", window, cx));
                self.close_slash();
                self.state.mention_open = false;
                self.state.model_menu_open = false;
                self.show_skills_notice(cx);
                self.focus_composer(window, cx);
            }
        }
    }

    /// Muestra en el aviso las skills disponibles (o avisa si no hay ninguna).
    /// Lo comparten el atajo `/skills` de `send_prompt` y `SlashAction::SkillList`.
    fn show_skills_notice(&mut self, cx: &mut Context<Self>) {
        let skills = crate::skills::load_skills(&self.state.workspace, &self.state_dir);
        if skills.is_empty() {
            self.state.push_notice(
                "No hay skills instaladas. Crea .kitsune/skills/<nombre>/SKILL.md, .skills/, .claude/skills/ o añade una en Ajustes → Memoria y aprendizaje.",
                true,
            );
        } else {
            const MAX_SKILLS_LIST: usize = 12;
            let mut parts: Vec<String> = skills
                .iter()
                .take(MAX_SKILLS_LIST)
                .map(|(meta, _)| format!("{} — {}", meta.name, meta.description))
                .collect();
            if skills.len() > MAX_SKILLS_LIST {
                parts.push("…".to_string());
            }
            self.state.push_notice(
                format!(
                    "Skills disponibles ({}): {}",
                    skills.len(),
                    parts.join(" · ")
                ),
                false,
            );
        }
        self.sync_list(true);
        cx.notify();
    }

    pub fn insert_mention_trigger(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let value = self.input.read(cx).value().to_string();
        let next = if value.is_empty() || value.ends_with(char::is_whitespace) {
            format!("{value}@")
        } else {
            format!("{value} @")
        };
        self.input
            .update(cx, |state, cx| state.set_value(next, window, cx));
        self.focus_composer(window, cx);
        self.on_input_change(cx);
        cx.notify();
    }

    // ------------------------------------------------------------------
    // Envío / parada / modos
    // ------------------------------------------------------------------

    pub fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.busy {
            return;
        }
        if self.state.slash_open && !self.filtered_slash().is_empty() {
            let idx = self.state.slash_index;
            self.accept_slash_index(idx, window, cx);
            return;
        }
        if self.state.mention_open {
            let idx = self.state.mention_index;
            self.accept_mention_index(idx, window, cx);
            return;
        }
        let text = self.input.read(cx).value().to_string();
        if text.trim().is_empty() && self.state.pending_attachments.is_empty() {
            return;
        }
        // Solo se limpia el input si el prompt se envió (o el atajo `/skills`
        // se consumió); ante un fallo se conserva el texto para reintentar.
        if self.send_prompt(text, cx) {
            self.input
                .update(cx, |state, cx| state.set_value("", window, cx));
            self.close_slash();
        }
        cx.notify();
    }

    /// Aviso cuando no hay ningún proveedor con API activa; no envía al motor.
    /// Si el descubrimiento sigue en curso, avisa de que hay que esperar.
    fn notify_no_active_model(&mut self, cx: &mut Context<Self>) {
        let discovering = self
            .state
            .discovery
            .values()
            .any(|s| matches!(s, crate::state::ProviderDiscoveryStatus::Loading));
        if discovering {
            self.state.push_notice(
                "Aún se están descubriendo los modelos; espera un momento.",
                false,
            );
        } else {
            self.state.push_notice(
                "No hay ningún proveedor con API activa. Añade una API key en Ajustes (Ctrl+,) → Proveedores y elige un modelo.",
                true,
            );
        }
        self.sync_list(true);
        cx.notify();
    }

    /// Envía un prompt al motor. Devuelve `true` si el input debe limpiarse
    /// (mensaje enviado o comando de atajo consumido como `/skills`) y `false`
    /// si no se envió por validación o fallo (se conserva el texto).
    fn send_prompt(&mut self, text: String, cx: &mut Context<Self>) -> bool {
        if self.state.busy {
            return false;
        }
        // Guarda defensiva para quick actions y llamadas directas.
        if !self.state.current_model_is_active() {
            self.notify_no_active_model(cx);
            return false;
        }
        let raw = text.trim().to_string();
        if raw.is_empty() && self.state.pending_attachments.is_empty() {
            return false;
        }
        // Atajos de skills: `/skills`, `/skill` o `/skill list` listan el catálogo
        // sin enviar nada al motor; `/skill <nombre> [extra]` expande el cuerpo de
        // la skill y lo envía como prompt.
        let mut title_source = raw.clone();
        let expanded = if raw == "/skills" || raw == "/skill list" || raw == "/skill" {
            self.show_skills_notice(cx);
            return true;
        } else if let Some(rest) = raw.strip_prefix("/skill ") {
            let rest = rest.trim();
            let (name, extra) = match rest.split_once(char::is_whitespace) {
                Some((name, extra)) => (name, extra.trim()),
                None => (rest, ""),
            };
            match crate::skills::read_skill(&self.state.workspace, &self.state_dir, name) {
                Some((meta, body)) => {
                    let instruction = if extra.is_empty() {
                        "Aplica esta skill al proyecto/objetivo actual."
                    } else {
                        extra
                    };
                    title_source = format!("/skill {}", meta.name);
                    format!(
                        "El usuario invocó la skill `{}` mediante el atajo /skill.\nAplica su contenido para esta petición.\n\n# Skill: {}\n{}\n\n---\nInstrucción del usuario: {}",
                        meta.name,
                        meta.name,
                        body.trim(),
                        instruction
                    )
                }
                None => {
                    self.state.push_notice(
                        format!(
                            "Skill '{name}' no encontrada. Escribe /skills para ver las disponibles."
                        ),
                        true,
                    );
                    self.sync_list(true);
                    cx.notify();
                    return false;
                }
            }
        } else {
            // Comandos `/` personalizados: se expande la plantilla antes de enviar.
            let global = self.state_dir.join("commands");
            crate::custom_commands::resolve_invocation(&self.state.workspace, Some(&global), &raw)
                .map(|(_, prompt)| prompt)
                .unwrap_or_else(|| raw.clone())
        };
        if expanded.trim().is_empty() && self.state.pending_attachments.is_empty() {
            self.state
                .push_notice("El comando no produjo ningún prompt.", true);
            self.sync_list(true);
            cx.notify();
            return false;
        }
        self.state.mention_open = false;
        self.state.model_menu_open = false;
        self.state.workspace_editor_open = false;
        self.state.menu_open = false;
        self.state.palette_open = false;
        self.close_slash();
        // Adjuntos multimedia pendientes: se envían al motor y se anotan en el
        // texto visible/historial para que la conversación refleje lo enviado.
        let attachment_names: Vec<String> = self
            .state
            .pending_attachments
            .iter()
            .map(|attachment| attachment.name.clone())
            .collect();
        let attachments = std::mem::take(&mut self.state.pending_attachments);
        let display_text = if attachments.is_empty() {
            expanded.clone()
        } else if expanded.trim().is_empty() {
            format!("[Adjuntos: {}]", attachment_names.join(", "))
        } else {
            format!(
                "{}\n\n[Adjuntos: {}]",
                expanded,
                attachment_names.join(", ")
            )
        };
        let session_title_source = if title_source.trim().is_empty() {
            attachment_names
                .first()
                .cloned()
                .unwrap_or_else(|| "Archivo adjunto".to_string())
        } else {
            title_source
        };
        let command = Command::Submit {
            text: expanded.clone(),
            mode: self.state.mode,
            agent_mode: self.state.agent_mode,
            model: self.state.model_id.clone(),
            attachments,
        };
        // Enviar al motor antes de registrar el mensaje en la UI: si el canal
        // está lleno no queda un mensaje de usuario huérfano en el historial.
        let sent = match self.cmd_tx.try_send(command) {
            Ok(()) => {
                self.state
                    .begin_prompt_with_title(&display_text, &session_title_source);
                self.state.busy = true;
                true
            }
            Err(err) => {
                let message = err.to_string();
                let failed = err.into_inner();
                if let Command::Submit { attachments, .. } = failed {
                    // Restaurar los adjuntos para que el usuario pueda reintentar.
                    self.state.pending_attachments = attachments;
                }
                self.state.push_notice(
                    format!("No se pudo enviar la petición al motor: {message}"),
                    true,
                );
                false
            }
        };
        self.sync_list(true);
        sent
    }

    pub fn apply_quick_action(
        &mut self,
        prompt: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.busy {
            return;
        }
        // Sin proveedor activo no se envía ni se borra el texto del composer.
        if !self.state.current_model_is_active() {
            self.notify_no_active_model(cx);
            return;
        }
        self.state.mention_open = false;
        self.state.settings_open = false;
        // Solo se limpia el composer si la acción rápida se envió de verdad.
        if self.send_prompt(prompt.to_string(), cx) {
            self.input
                .update(cx, |state, cx| state.set_value("", window, cx));
            self.close_slash();
        }
        cx.notify();
    }

    pub fn stop(&mut self, cx: &mut Context<Self>) {
        if !self.state.busy {
            return;
        }
        let _ = self.cmd_tx.try_send(Command::Cancel);
        cx.notify();
    }

    pub fn toggle_mode(&mut self, cx: &mut Context<Self>) {
        if self.state.busy {
            self.state
                .push_notice("Cambia el modo cuando termine el turno o cancélalo.", true);
            self.sync_list(true);
            cx.notify();
            return;
        }
        let mode = self.state.mode.toggled();
        self.state.mode = mode;
        self.state.mode_from_cli = false;
        self.state.persisted_mode = Some(mode);
        let _ = self.cmd_tx.try_send(Command::SetMode { mode });
        self.persist_preferences();
        cx.notify();
    }

    /// Alterna PLAN <-> BUILD (selector del composer o tecla Tab con input vacío).
    pub fn toggle_agent_mode(&mut self, cx: &mut Context<Self>) {
        if self.state.busy {
            self.state
                .push_notice("Cambia el modo cuando termine el turno o cancélalo.", true);
            self.sync_list(true);
            cx.notify();
            return;
        }
        let mode = self.state.agent_mode.toggled();
        self.state.agent_mode = mode;
        let _ = self.cmd_tx.try_send(Command::SetAgentMode { mode });
        self.state.push_notice(
            if mode == AgentMode::Plan {
                "Modo PLAN activado: solo lectura/análisis (blood_map, bgrep, bfd, read_file)."
            } else {
                "Modo BUILD activado: edición y verificación autónomas completas."
            },
            false,
        );
        self.persist_preferences();
        self.sync_list(true);
        cx.notify();
    }

    pub fn toggle_model_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let open = !self.state.model_menu_open;
        self.state.model_menu_open = open;
        if open {
            self.state.reasoning_menu_open = false;
        }
        // Al abrir o cerrar se limpia el filtro del popover.
        self.state.model_query.clear();
        self.composer_model_search
            .update(cx, |s, cx| s.set_value("", window, cx));
        if open {
            self.close_slash();
            self.state.mention_open = false;
            self.state.context_panel_open = false;
            self.composer_model_search
                .update(cx, |s, cx| s.focus(window, cx));
        } else {
            // Al cerrar el popover el foco vuelve al composer.
            self.focus_composer(window, cx);
        }
        cx.notify();
    }

    /// Abre o cierra el menú rápido de razonamiento junto al modelo activo.
    pub fn toggle_reasoning_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let open = !self.state.reasoning_menu_open;
        self.state.reasoning_menu_open = open;
        if open {
            self.state.model_menu_open = false;
            self.close_slash();
            self.state.mention_open = false;
            self.state.context_panel_open = false;
        }
        self.focus_composer(window, cx);
        cx.notify();
    }

    pub fn choose_model(&mut self, model_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.busy {
            self.state.push_notice(
                "Cambia el modelo cuando termine el turno o cancélalo.",
                true,
            );
            self.sync_list(true);
            cx.notify();
            return;
        }
        // Solo se puede activar un modelo visible: proveedor con API activa y
        // no oculto en Ajustes → Modelos.
        let visible = self
            .state
            .models
            .iter()
            .find(|m| m.id == model_id)
            .is_some_and(|m| self.state.model_is_visible(m));
        if !visible {
            self.state.push_notice(
                "Ese modelo no está disponible: su proveedor no tiene una API activa o el modelo está oculto en Ajustes → Modelos.",
                true,
            );
            self.sync_list(true);
            cx.notify();
            return;
        }
        self.state.onboarding_user_picked_model = true;
        let effort_before = self.state.reasoning_effort.clone();
        self.state.select_model_local(model_id);
        self.state.model_query.clear();
        self.composer_model_search
            .update(cx, |s, cx| s.set_value("", window, cx));
        let _ = self.cmd_tx.try_send(Command::SetModel {
            model: model_id.to_string(),
        });
        if self.state.reasoning_effort != effort_before {
            let _ = self.cmd_tx.try_send(Command::SetReasoningEffort {
                effort: self.state.reasoning_effort.clone(),
            });
        }
        self.warm_local_if_selected();
        self.persist_sessions();
        self.persist_preferences();
        self.focus_composer(window, cx);
        cx.notify();
    }

    /// Cambia el esfuerzo de razonamiento solicitado al motor y lo persiste.
    pub fn set_reasoning_effort(&mut self, effort: &str, cx: &mut Context<Self>) {
        let normalized = crate::state::normalize_reasoning_effort(effort);
        self.state.reasoning_effort = normalized.clone();
        self.state.reasoning_menu_open = false;
        let _ = self
            .cmd_tx
            .try_send(Command::SetReasoningEffort { effort: normalized });
        self.persist_preferences();
        cx.notify();
    }

    /// Fija un modelo visible como modelo predeterminado (guía de configuración):
    /// valida visibilidad, actualiza estado/motor y persiste preferencias.
    pub fn set_default_model(&mut self, model_id: &str, cx: &mut Context<Self>) {
        let visible = self
            .state
            .models
            .iter()
            .find(|m| m.id == model_id)
            .is_some_and(|m| self.state.model_is_visible(m));
        if !visible {
            self.state.push_notice(
                "Ese modelo no está disponible: su proveedor no tiene una API activa o el modelo está oculto en Ajustes → Modelos.",
                true,
            );
            self.sync_list(true);
            cx.notify();
            return;
        }
        self.state.onboarding_user_picked_model = true;
        let effort_before = self.state.reasoning_effort.clone();
        self.state.select_model_local(model_id);
        let _ = self.cmd_tx.try_send(Command::SetModel {
            model: model_id.to_string(),
        });
        if self.state.reasoning_effort != effort_before {
            let _ = self.cmd_tx.try_send(Command::SetReasoningEffort {
                effort: self.state.reasoning_effort.clone(),
            });
        }
        self.warm_local_if_selected();
        self.persist_preferences();
        let display = self.state.current_model_label();
        self.state
            .push_notice(format!("Modelo predeterminado: {display}"), false);
        self.sync_list(true);
        cx.notify();
    }

    /// Si el usuario no eligió un modelo explícitamente en la guía, selecciona
    /// automáticamente el mejor de los que funcionan (o el mejor visible si aún
    /// no hay prueba de salud). Devuelve `true` si cambió la selección.
    fn apply_best_default_model_if_unpicked(&mut self) -> bool {
        if self.state.onboarding_user_picked_model {
            return false;
        }
        let visible = self.state.engine_models();
        let working: Vec<ModelSpec> = if self.state.model_probe_working.is_empty() {
            Vec::new()
        } else {
            visible
                .iter()
                .filter(|model| {
                    self.state
                        .model_probe_working
                        .iter()
                        .any(|id| id == &model.id)
                })
                .cloned()
                .collect()
        };
        let candidates: &[ModelSpec] = if !working.is_empty() {
            &working
        } else if self.state.model_probe_running {
            &[]
        } else {
            &visible
        };
        let Some(best) = crate::state::AppState::pick_best_model(candidates).cloned() else {
            return false;
        };
        if self.state.model_id == best.id {
            return false;
        }
        self.state.select_model_local(&best.id);
        let _ = self.cmd_tx.try_send(Command::SetModel { model: best.id });
        self.warm_local_if_selected();
        true
    }

    // ---------- Adjuntos multimedia (imágenes / vídeos) ----------

    fn current_model_allows_vision(&self) -> bool {
        self.state
            .current_model()
            .map(|m| m.supports_vision())
            .unwrap_or(false)
    }

    /// Abre el selector nativo de imágenes/vídeos (en hilo aparte) y añade el
    /// archivo elegido como adjunto pendiente del composer.
    pub fn attach_media_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(model) = self.state.current_model().cloned() else {
            self.state.push_notice(
                "El modelo actual no admite imágenes/vídeos. Elige un modelo con visión.",
                true,
            );
            self.sync_list(true);
            cx.notify();
            return;
        };
        if !model.supports_vision() {
            self.state.push_notice(
                "El modelo actual no admite imágenes/vídeos. Elige un modelo con visión.",
                true,
            );
            self.sync_list(true);
            cx.notify();
            return;
        }
        let allow_video = model.supports_video();
        let initial = if self.state.workspace.is_dir() {
            Some(self.state.workspace.clone())
        } else {
            None
        };
        let (tx, rx) = async_channel::bounded::<Option<PathBuf>>(1);
        std::thread::spawn(move || {
            let picked = crate::folder_picker::pick_media_file(initial.as_deref(), allow_video);
            let _ = tx.send_blocking(picked);
        });
        cx.spawn_in(window, async move |weak, cx| {
            if let Ok(Some(picked)) = rx.recv().await {
                let picked = crate::clean_windows_path(picked);
                let _ = weak.update_in(cx, |view: &mut AppView, _window, cx| {
                    view.add_attachment_from_path(picked, cx);
                });
            }
        })
        .detach();
    }

    /// Lee y codifica en base64 un archivo multimedia local, validando tipo y
    /// tamaño y que el modelo activo admita esa modalidad.
    pub fn add_attachment_from_path(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let path = crate::clean_windows_path(path);
        let Some((kind, mime)) = media_kind_for_path(&path) else {
            self.state.push_notice(
                "Formato no admitido. Adjunta imágenes (png, jpg, jpeg, webp, gif, bmp) o vídeos (mp4, webm, mov, mkv, avi).",
                true,
            );
            self.sync_list(true);
            cx.notify();
            return;
        };
        let is_video = matches!(&kind, AttachmentKind::Video);
        let supports_vision = self.current_model_allows_vision();
        let supports_video = self
            .state
            .current_model()
            .map(|m| m.supports_video())
            .unwrap_or(false);
        if is_video && !supports_video {
            self.state
                .push_notice("El modelo actual no admite vídeo.", true);
            self.sync_list(true);
            cx.notify();
            return;
        }
        if !is_video && !supports_vision {
            self.state.push_notice(
                "El modelo actual no admite imágenes. Elige un modelo con visión.",
                true,
            );
            self.sync_list(true);
            cx.notify();
            return;
        }
        let limit = if is_video {
            MAX_VIDEO_ATTACHMENT_BYTES
        } else {
            MAX_IMAGE_ATTACHMENT_BYTES
        };
        let limit_mb = if is_video { 80 } else { 20 };
        let too_large_notice = || {
            format!(
                "El archivo supera el límite de {limit_mb} MB para {}.",
                if is_video { "vídeos" } else { "imágenes" }
            )
        };
        match std::fs::metadata(&path) {
            Ok(meta) if meta.len() > limit as u64 => {
                self.state.push_notice(too_large_notice(), true);
                self.sync_list(true);
                cx.notify();
                return;
            }
            Err(err) => {
                self.state
                    .push_notice(format!("No se pudo leer el archivo adjunto: {err}"), true);
                self.sync_list(true);
                cx.notify();
                return;
            }
            Ok(_) => {}
        }
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) => {
                self.state
                    .push_notice(format!("No se pudo leer el archivo adjunto: {err}"), true);
                self.sync_list(true);
                cx.notify();
                return;
            }
        };
        if bytes.len() > limit {
            self.state.push_notice(too_large_notice(), true);
            self.sync_list(true);
            cx.notify();
            return;
        }
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "adjunto".to_string());
        let size_bytes = bytes.len() as u64;
        let attachment = Attachment {
            kind,
            name: name.clone(),
            mime: mime.to_string(),
            data_base64: base64_encode(&bytes),
            size_bytes,
            path: Some(path.display().to_string()),
        };
        self.state.pending_attachments.push(attachment);
        self.state
            .push_notice(format!("Adjunto añadido: {name}"), false);
        self.sync_list(true);
        cx.notify();
    }

    fn attach_clipboard_image(&mut self, image: &gpui::Image, cx: &mut Context<Self>) {
        if !self.current_model_allows_vision() {
            self.state.push_notice(
                "El modelo actual no admite imágenes. Elige un modelo con visión.",
                true,
            );
            self.sync_list(true);
            cx.notify();
            return;
        }
        let bytes = image.bytes();
        if bytes.is_empty() {
            self.state
                .push_notice("La imagen del portapapeles está vacía.", true);
            self.sync_list(true);
            cx.notify();
            return;
        }
        if bytes.len() > MAX_IMAGE_ATTACHMENT_BYTES {
            self.state.push_notice(
                "La imagen del portapapeles supera el límite de 20 MB.",
                true,
            );
            self.sync_list(true);
            cx.notify();
            return;
        }
        let (mime, ext) = match image.format {
            gpui::ImageFormat::Png => ("image/png", "png"),
            gpui::ImageFormat::Jpeg => ("image/jpeg", "jpeg"),
            gpui::ImageFormat::Webp => ("image/webp", "webp"),
            gpui::ImageFormat::Gif => ("image/gif", "gif"),
            gpui::ImageFormat::Bmp => ("image/bmp", "bmp"),
            _ => ("image/png", "png"),
        };
        let name = format!("portapapeles.{ext}");
        let size_bytes = bytes.len() as u64;
        let attachment = Attachment {
            kind: AttachmentKind::Image,
            name: name.clone(),
            mime: mime.to_string(),
            data_base64: base64_encode(bytes),
            size_bytes,
            path: None,
        };
        self.state.pending_attachments.push(attachment);
        self.state
            .push_notice(format!("Adjunto añadido: {name}"), false);
        self.sync_list(true);
        cx.notify();
    }

    /// Intercepta el pegado (`Ctrl+V`) del composer: imágenes del portapapeles o
    /// archivos multimedia copiados se añaden como adjuntos y consumen el paste
    /// (`true`). El texto normal devuelve `false` para seguir el flujo estándar.
    pub fn add_attachment_from_clipboard_item(
        &mut self,
        item: &gpui::ClipboardItem,
        cx: &mut Context<Self>,
    ) -> bool {
        if let Some(image) = item.entries().iter().find_map(|entry| match entry {
            gpui::ClipboardEntry::Image(image) => Some(image),
            _ => None,
        }) {
            self.attach_clipboard_image(image, cx);
            return true;
        }
        let media_paths: Vec<PathBuf> = item
            .entries()
            .iter()
            .filter_map(|entry| match entry {
                gpui::ClipboardEntry::ExternalPaths(paths) => Some(paths),
                _ => None,
            })
            .flat_map(|paths| paths.paths().iter().cloned())
            .filter(|path| media_kind_for_path(path).is_some())
            .collect();
        let handled = !media_paths.is_empty();
        for path in media_paths {
            self.add_attachment_from_path(path, cx);
        }
        handled
    }

    pub fn remove_pending_attachment(&mut self, idx: usize, cx: &mut Context<Self>) {
        if idx < self.state.pending_attachments.len() {
            self.state.pending_attachments.remove(idx);
            self.sync_list(false);
            cx.notify();
        }
    }

    /// Alterna si Ajustes → Modelos lista también los modelos ocultos
    /// (atenuados). Es un estado efímero de la sesión, no se persiste.
    pub fn toggle_settings_hidden_models(&mut self, cx: &mut Context<Self>) {
        self.state.show_hidden_models = !self.state.show_hidden_models;
        cx.notify();
    }

    /// Muestra u oculta un modelo del selector desde Ajustes → Modelos.
    /// Al ocultar el modelo activo, el estado elige otro visible y se sincroniza
    /// el catálogo del motor (que solo recibe modelos visibles).
    pub fn toggle_model_enabled(&mut self, model_id: &str, cx: &mut Context<Self>) {
        let was_hidden = self.state.model_is_disabled(model_id);
        let make_visible = was_hidden;
        match self.state.set_model_visible(model_id, make_visible) {
            Ok(()) => {
                let label = self
                    .state
                    .models
                    .iter()
                    .find(|m| m.id == model_id)
                    .map(|m| m.display.clone())
                    .unwrap_or_else(|| model_id.to_string());
                self.state.push_notice(
                    if make_visible {
                        format!("Modelo visible: {label}.")
                    } else {
                        format!(
                            "Modelo oculto del selector: {label}. Puedes volver a mostrarlo en Ajustes → Modelos."
                        )
                    },
                    false,
                );
                self.persist_preferences();
                self.persist_sessions();
                self.send_models_to_engine();
            }
            Err(err) => {
                self.state.push_notice(err, true);
            }
        }
        self.sync_list(true);
        cx.notify();
    }

    pub fn toggle_sidebar(&mut self) {
        self.state.sidebar_collapsed = !self.state.sidebar_collapsed;
        self.persist_preferences();
    }

    pub fn toggle_inspector(&mut self) {
        self.state.inspector_open = !self.state.inspector_open;
    }

    // ------------------------------------------------------------------
    // Pestañas de sesión
    // ------------------------------------------------------------------

    pub fn new_session(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.busy {
            self.state.push_notice(
                "Hay un turno en curso: detenlo con Esc antes de abrir otra sesión.",
                true,
            );
            self.sync_list(true);
            cx.notify();
            return;
        }
        self.state.menu_open = false;
        self.state.palette_open = false;
        self.state.model_menu_open = false;
        self.state.mention_open = false;
        self.state.context_panel_open = false;
        self.reset_inspector_quick_fields();
        self.close_slash();
        self.state.workspace_editor_open = false;
        self.state.settings_open = false;
        // Si la pestaña activa tiene conversación, se conserva como snapshot y se
        // abre una pestaña nueva en blanco; si está vacía (o no hay pestañas), se
        // permanece en la bienvenida sin acumular pestañas vacías.
        if self.state.has_active_tab() && self.state.has_conversation() {
            self.state.snapshot_active_tab();
            let idx = self.state.push_empty_tab();
            let _ = self.state.load_tab_snapshot(idx);
        } else {
            self.state.reset_visible_session();
        }
        self.reset_rename_state(window, cx);
        self.input
            .update(cx, |state, cx| state.set_value("", window, cx));
        let _ = self.cmd_tx.try_send(Command::NewSession);
        self.sync_list(true);
        self.focus_composer(window, cx);
        self.persist_sessions();
        cx.notify();
    }

    pub fn switch_tab(&mut self, idx: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.busy || idx >= self.state.tabs.len() || idx == self.state.active_tab {
            return;
        }
        self.state.snapshot_active_tab();
        let model_changed = self.state.load_tab_snapshot(idx);
        let history = self.state.active_history();
        self.close_overlays_on_tab_change();
        self.reset_rename_state(window, cx);
        self.input
            .update(cx, |state, cx| state.set_value("", window, cx));
        if let Some(model_id) = model_changed {
            let _ = self.cmd_tx.try_send(Command::SetModel { model: model_id });
            self.warm_local_if_selected();
        }
        let _ = self.cmd_tx.try_send(Command::RestoreSession {
            history,
            session_cost_usd: self.state.telemetry.session_cost_usd,
            compression_saved_tokens: self.state.telemetry.compression_saved_tokens,
            prune_saved_tokens: self.state.telemetry.prune_saved_tokens,
        });
        self.sync_list(true);
        self.focus_composer(window, cx);
        self.persist_sessions();
        cx.notify();
    }

    fn switch_tab_relative(&mut self, delta: i32, window: &mut Window, cx: &mut Context<Self>) {
        let len = self.state.tabs.len();
        if len == 0 || self.state.busy || (len == 1 && self.state.has_active_tab()) {
            return;
        }
        let next = if !self.state.has_active_tab() {
            if delta >= 0 { 0 } else { len - 1 }
        } else {
            (self.state.active_tab as i32 + delta).rem_euclid(len as i32) as usize
        };
        self.switch_tab(next, window, cx);
    }

    pub fn close_tab(&mut self, idx: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.busy || idx >= self.state.tabs.len() {
            return;
        }
        // Última pestaña: se elimina de verdad y se vuelve a la ventana de
        // bienvenida (sin crear pestañas "Sesión N" nuevas en bucle).
        if self.state.tabs.len() <= 1 {
            self.state.tabs.clear();
            self.state.active_tab = 0;
            self.state.reset_visible_session();
            self.close_overlays_on_tab_change();
            self.reset_rename_state(window, cx);
            self.input
                .update(cx, |state, cx| state.set_value("", window, cx));
            let _ = self.cmd_tx.try_send(Command::NewSession);
            self.sync_list(true);
            self.focus_composer(window, cx);
            self.persist_sessions();
            cx.notify();
            return;
        }
        let closing_active = idx == self.state.active_tab;
        if closing_active {
            self.state.tabs.remove(idx);
            let next = idx.min(self.state.tabs.len() - 1);
            let model_changed = self.state.load_tab_snapshot(next);
            let history = self.state.active_history();
            self.close_overlays_on_tab_change();
            self.reset_rename_state(window, cx);
            self.input
                .update(cx, |state, cx| state.set_value("", window, cx));
            if let Some(model_id) = model_changed {
                let _ = self.cmd_tx.try_send(Command::SetModel { model: model_id });
                self.warm_local_if_selected();
            }
            let _ = self.cmd_tx.try_send(Command::RestoreSession {
                history,
                session_cost_usd: self.state.telemetry.session_cost_usd,
                compression_saved_tokens: self.state.telemetry.compression_saved_tokens,
                prune_saved_tokens: self.state.telemetry.prune_saved_tokens,
            });
            self.sync_list(true);
            self.focus_composer(window, cx);
        } else {
            self.state.tabs.remove(idx);
            self.reset_rename_state(window, cx);
            if self.state.active_tab > idx {
                self.state.active_tab -= 1;
            }
        }
        self.persist_sessions();
        cx.notify();
    }

    /// Cierra overlays transitorios y campos del quick-open al cambiar de
    /// pestaña activa (también usado al cerrar la última pestaña).
    fn close_overlays_on_tab_change(&mut self) {
        self.state.menu_open = false;
        self.state.palette_open = false;
        self.state.model_menu_open = false;
        self.state.context_panel_open = false;
        self.state.settings_open = false;
        self.reset_inspector_quick_fields();
    }

    /// Descarta el renombrado en línea y limpia su input.
    fn reset_rename_state(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.rename_target = None;
        self.session_rename_input
            .update(cx, |s, cx| s.set_value("", window, cx));
    }

    // ---------- Renombrar / eliminar sesiones desde la barra lateral ----------

    pub fn begin_rename_session(
        &mut self,
        idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(title) = self.state.tabs.get(idx).map(|tab| tab.title.clone()) else {
            return;
        };
        self.rename_target = Some(idx);
        self.session_rename_input
            .update(cx, |s, cx| s.set_value(title, window, cx));
        self.session_rename_input
            .update(cx, |s, cx| s.focus(window, cx));
        cx.notify();
    }

    pub fn commit_rename_session(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(idx) = self.rename_target else {
            return;
        };
        let title = self.session_rename_input.read(cx).value().to_string();
        let renamed = self.state.rename_tab(idx, &title);
        if renamed {
            self.persist_sessions();
        }
        self.rename_target = None;
        self.session_rename_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.focus_composer(window, cx);
        cx.notify();
    }

    pub fn cancel_rename_session(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reset_rename_state(window, cx);
        self.focus_composer(window, cx);
        cx.notify();
    }

    pub fn delete_session(&mut self, idx: usize, window: &mut Window, cx: &mut Context<Self>) {
        if idx >= self.state.tabs.len() {
            return;
        }
        if self.state.busy {
            self.state.push_notice(
                "Hay un turno en curso: detenlo con Esc antes de cerrar la sesión.",
                true,
            );
            self.sync_list(true);
            cx.notify();
            return;
        }
        let was_rename_target = self.rename_target == Some(idx);
        self.close_tab(idx, window, cx);
        if was_rename_target
            || self
                .rename_target
                .is_some_and(|t| t >= self.state.tabs.len())
        {
            self.rename_target = None;
        }
        cx.notify();
    }

    // ------------------------------------------------------------------
    // Ajustes (vista dedicada, Ctrl+,)
    // ------------------------------------------------------------------

    pub fn toggle_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.settings_open {
            self.close_settings(cx);
        } else {
            self.open_settings(window, cx);
        }
        cx.notify();
    }

    pub fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let state = &self.state;
        let api = state.api_key_override.clone();
        let base = state.base_url_override.clone();
        let steps = state.max_steps.to_string();
        let cost = format!("{:.2}", state.max_turn_cost);
        let pct = format!("{:.0}", state.compact_pct);
        self.state.settings_open = true;
        self.state.model_menu_open = false;
        self.state.mention_open = false;
        self.state.context_panel_open = false;
        self.close_slash();
        self.state.workspace_editor_open = false;
        self.state.menu_open = false;
        self.state.palette_open = false;
        self.state.settings_search.clear();
        self.settings_search_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.state.models_search.clear();
        self.settings_models_search
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.state.model_query.clear();
        self.composer_model_search
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.settings_api_key
            .update(cx, |s, cx| s.set_value(api, window, cx));
        self.settings_base_url
            .update(cx, |s, cx| s.set_value(base, window, cx));
        self.settings_max_steps
            .update(cx, |s, cx| s.set_value(steps, window, cx));
        self.settings_max_cost
            .update(cx, |s, cx| s.set_value(cost, window, cx));
        self.settings_compact_pct
            .update(cx, |s, cx| s.set_value(pct, window, cx));
        self.populate_provider_inputs(window, cx);
    }

    fn populate_provider_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let idx = self
            .state
            .provider_editing
            .min(self.state.provider_keys.len().saturating_sub(1));
        let (key, base) = self
            .state
            .provider_keys
            .get(idx)
            .map(|c| (c.key.clone(), c.base_url.clone()))
            .unwrap_or_default();
        self.settings_provider_key
            .update(cx, |s, cx| s.set_value(key, window, cx));
        self.settings_provider_base
            .update(cx, |s, cx| s.set_value(base, window, cx));
    }

    pub fn close_settings(&mut self, cx: &mut Context<Self>) {
        self.state.settings_open = false;
        cx.notify();
    }

    pub fn select_settings_section(
        &mut self,
        section: SettingsSection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.settings_section = section;
        self.state.settings_search.clear();
        self.settings_search_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.state.models_search.clear();
        self.settings_models_search
            .update(cx, |s, cx| s.set_value("", window, cx));
        cx.notify();
    }

    pub fn save_settings(&mut self, cx: &mut Context<Self>) {
        let api_key = self.settings_api_key.read(cx).value().trim().to_string();
        let base_url = self.settings_base_url.read(cx).value().trim().to_string();
        let max_steps = self
            .settings_max_steps
            .read(cx)
            .value()
            .trim()
            .parse::<u32>()
            .unwrap_or(24)
            .clamp(2, 64);
        let max_cost_raw = self
            .settings_max_cost
            .read(cx)
            .value()
            .trim()
            .replace(',', ".")
            .parse::<f64>()
            .unwrap_or(1.5);
        let max_turn_cost = if max_cost_raw.is_finite() && max_cost_raw > 0.0 {
            max_cost_raw.clamp(0.01, 500.0)
        } else {
            0.0
        };
        let compact_pct = self
            .settings_compact_pct
            .read(cx)
            .value()
            .trim()
            .trim_end_matches('%')
            .parse::<f32>()
            .unwrap_or(75.0)
            .clamp(30.0, 95.0);
        self.state.api_key_override = api_key.clone();
        self.state.base_url_override = base_url.clone();
        self.state.max_steps = max_steps;
        self.state.max_turn_cost = max_turn_cost;
        self.state.compact_pct = compact_pct;
        let _ = self.cmd_tx.try_send(Command::SetRuntimeConfig {
            api_key,
            base_url,
            max_steps,
            max_turn_cost,
            compact_pct,
        });
        self.state.push_notice(
            format!(
                "Ajustes guardados: pasos máx. {max_steps}, coste máx. ${max_turn_cost:.2}/turno, auto-compactación al {compact_pct:.0}%{}.",
                if self.state.api_key_override.is_empty() {
                    ""
                } else {
                    " · override global de sesión activo"
                }
            ),
            false,
        );
        self.persist_preferences();
        self.sync_list(true);
        cx.notify();
    }

    pub fn reset_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.state.api_key_override.clear();
        self.state.base_url_override.clear();
        self.state.max_steps = 24;
        self.state.max_turn_cost = 1.50;
        self.state.compact_pct = 75.0;
        self.state.font_family = String::new();
        Self::apply_font_family_in_theme(&self.state.font_family, cx);
        self.settings_api_key
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.settings_base_url
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.settings_max_steps
            .update(cx, |s, cx| s.set_value("24", window, cx));
        self.settings_max_cost
            .update(cx, |s, cx| s.set_value("1.50", window, cx));
        self.settings_compact_pct
            .update(cx, |s, cx| s.set_value("75", window, cx));
        let _ = self.cmd_tx.try_send(Command::SetRuntimeConfig {
            api_key: String::new(),
            base_url: String::new(),
            max_steps: 24,
            max_turn_cost: 1.50,
            compact_pct: 75.0,
        });
        self.state
            .push_notice("Ajustes restablecidos a los valores por defecto.", false);
        self.persist_preferences();
        self.sync_list(true);
        cx.notify();
    }

    pub fn set_autonomy_from_settings(&mut self, mode: AutonomyMode, cx: &mut Context<Self>) {
        if self.state.busy {
            self.state
                .push_notice("Cambia el modo cuando termine el turno o cancélalo.", true);
            self.sync_list(true);
            cx.notify();
            return;
        }
        self.state.mode = mode;
        self.state.mode_from_cli = false;
        self.state.persisted_mode = Some(mode);
        let _ = self.cmd_tx.try_send(Command::SetMode { mode });
        self.persist_preferences();
        cx.notify();
    }

    pub fn set_agent_mode_from_settings(&mut self, mode: AgentMode, cx: &mut Context<Self>) {
        if self.state.busy {
            self.state
                .push_notice("Cambia el modo cuando termine el turno o cancélalo.", true);
            self.sync_list(true);
            cx.notify();
            return;
        }
        self.state.agent_mode = mode;
        let _ = self.cmd_tx.try_send(Command::SetAgentMode { mode });
        self.persist_preferences();
        cx.notify();
    }

    // ---------- Proveedores ----------

    /// Revalida las selecciones tras cambiar credenciales/descubrimiento:
    /// mantiene un modelo activo si existe, sincroniza el catálogo con el motor
    /// y limpia el modelo explícito de sub-agente si quedó inactivo.
    fn revalidate_active_selections(&mut self) {
        self.state.keep_model_selection_valid();
        self.send_models_to_engine();
        let subagent_inactive = self.state.subagent_model.as_ref().is_some_and(|id| {
            !self
                .state
                .models
                .iter()
                .any(|m| m.id == *id && self.state.model_is_visible(m))
        });
        if subagent_inactive {
            self.state.subagent_model = None;
            let _ = self
                .cmd_tx
                .try_send(Command::SetSubagentModel { model: None });
        }
        self.persist_preferences();
    }

    fn commit_provider_draft(&mut self, cx: &mut Context<Self>) {
        let len = self.state.provider_keys.len();
        if len == 0 {
            return;
        }
        let idx = self.state.provider_editing.min(len - 1);
        let key = self
            .settings_provider_key
            .read(cx)
            .value()
            .trim()
            .to_string();
        let base = self
            .settings_provider_base
            .read(cx)
            .value()
            .trim()
            .to_string();
        if let Some(cred) = self.state.provider_keys.get_mut(idx) {
            cred.key = key;
            cred.base_url = base;
        }
        let creds = self.state.provider_keys.clone();
        let _ = self.cmd_tx.try_send(Command::SetProviderKeys { creds });
        // Revalidar modelo activo, catálogo del motor y sub-agente explícito.
        self.revalidate_active_selections();
        self.persist_preferences();
    }

    pub fn select_provider(&mut self, idx: usize, window: &mut Window, cx: &mut Context<Self>) {
        if idx >= self.state.provider_keys.len() {
            return;
        }
        if idx != self.state.provider_editing {
            self.commit_provider_draft(cx);
            self.state.provider_editing = idx;
            self.populate_provider_inputs(window, cx);
        }
        self.settings_provider_key
            .update(cx, |s, cx| s.focus(window, cx));
        cx.notify();
    }

    pub fn save_provider(&mut self, cx: &mut Context<Self>) {
        self.commit_provider_draft(cx);
        let idx = self
            .state
            .provider_editing
            .min(self.state.provider_keys.len().saturating_sub(1));
        if let Some(cred) = self.state.provider_keys.get(idx).cloned() {
            // Guardar la conexión reactiva el proveedor si estaba desactivado.
            self.state
                .set_provider_disabled(&cred.env, &cred.label, false);
            let _ = self.cmd_tx.try_send(Command::SetDisabledProviders {
                providers: self.state.disabled_providers.clone(),
            });
            let state_text = if cred.has_key() {
                "key de sesión guardada"
            } else {
                "sin key (se usará la variable de entorno si existe)"
            };
            self.state.push_notice(
                format!(
                    "Proveedor {} actualizado · {} · base URL {}.",
                    cred.label,
                    state_text,
                    if cred.base_url.is_empty() {
                        "por defecto"
                    } else {
                        cred.base_url.as_str()
                    }
                ),
                false,
            );
            self.persist_preferences();
            // Al guardar la conexión se consultan los modelos disponibles.
            self.start_model_discovery(cred, cx, false);
        }
        self.sync_list(true);
        cx.notify();
    }

    pub fn disconnect_provider(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let len = self.state.provider_keys.len();
        if len == 0 {
            return;
        }
        let idx = self.state.provider_editing.min(len - 1);
        let cleared = if let Some(cred) = self.state.provider_keys.get_mut(idx) {
            cred.key.clear();
            cred.base_url.clear();
            Some((cred.env.clone(), cred.label.clone()))
        } else {
            None
        };
        if let Some((env, label)) = cleared {
            self.state.set_provider_disabled(&env, &label, true);
            self.state.push_notice(
                format!(
                    "Proveedor {label} desactivado. Se ignorará también su variable de entorno hasta que lo reconectes."
                ),
                false,
            );
            let creds = self.state.provider_keys.clone();
            let _ = self.cmd_tx.try_send(Command::SetProviderKeys { creds });
            let _ = self.cmd_tx.try_send(Command::SetDisabledProviders {
                providers: self.state.disabled_providers.clone(),
            });
            self.state.clear_provider_discovery(&env, &label);
            self.revalidate_active_selections();
            self.send_models_to_engine();
        }
        self.populate_provider_inputs(window, cx);
        self.persist_preferences();
        self.sync_list(true);
        cx.notify();
    }

    /// Reactiva el proveedor seleccionado en Ajustes → Proveedores tras
    /// desconectarlo: vuelve a usar su key de sesión o su variable de entorno
    /// y relanza el descubrimiento de modelos.
    pub fn reconnect_provider(&mut self, cx: &mut Context<Self>) {
        let len = self.state.provider_keys.len();
        if len == 0 {
            return;
        }
        let idx = self.state.provider_editing.min(len - 1);
        let Some(cred) = self.state.provider_keys.get(idx).cloned() else {
            return;
        };
        let env = cred.env.clone();
        let label = cred.label.clone();
        self.state.set_provider_disabled(&env, &label, false);
        let creds = self.state.provider_keys.clone();
        let _ = self.cmd_tx.try_send(Command::SetProviderKeys { creds });
        let _ = self.cmd_tx.try_send(Command::SetDisabledProviders {
            providers: self.state.disabled_providers.clone(),
        });
        self.persist_preferences();
        self.state.push_notice(
            format!("Proveedor {label} reactivado; descubriendo modelos…"),
            false,
        );
        self.start_model_discovery(cred, cx, false);
        self.sync_list(true);
        cx.notify();
    }

    // ---------- Roles de sub-agentes ----------

    pub fn set_subagent_model(&mut self, model: Option<String>, cx: &mut Context<Self>) {
        self.state.subagent_model = model.clone();
        let _ = self.cmd_tx.try_send(Command::SetSubagentModel { model });
        self.persist_preferences();
        cx.notify();
    }

    /// Perfil automático de `spawn_subagent` (Rápido / Equilibrado / Inteligente).
    pub fn set_subagent_profile(&mut self, profile: SubagentProfile, cx: &mut Context<Self>) {
        self.state.subagent_profile = profile;
        self.state.subagent_model = None;
        let _ = self
            .cmd_tx
            .try_send(Command::SetSubagentModel { model: None });
        let _ = self
            .cmd_tx
            .try_send(Command::SetSubagentProfile { profile });
        self.persist_preferences();
        cx.notify();
    }

    /// Comportamiento del agente (Ajustes → Comportamiento).
    pub fn set_agent_behavior_from_settings(
        &mut self,
        behavior: AgentBehavior,
        cx: &mut Context<Self>,
    ) {
        self.state.agent_behavior = behavior;
        let _ = self.cmd_tx.try_send(Command::SetAgentBehavior { behavior });
        self.persist_preferences();
        cx.notify();
    }

    // ---------- Extensiones & Skills ----------

    fn send_extensions(&mut self) {
        // Solo extensiones: las tools MCP deshabilitadas ya se filtran en el
        // cliente a partir de `SetExtensions` (sin refresco MCP duplicado).
        let _ = self.cmd_tx.try_send(Command::SetExtensions {
            agents_md: self.state.use_agents_md,
            skill_md: self.state.use_skill_md,
            disabled_tools: self.state.disabled_tools.clone(),
        });
    }

    pub fn toggle_extensions_agents(&mut self, cx: &mut Context<Self>) {
        self.state.use_agents_md = !self.state.use_agents_md;
        self.send_extensions();
        self.persist_preferences();
        cx.notify();
    }

    pub fn toggle_extensions_skills(&mut self, cx: &mut Context<Self>) {
        self.state.use_skill_md = !self.state.use_skill_md;
        self.send_extensions();
        self.persist_preferences();
        cx.notify();
    }

    pub fn toggle_tool_enabled(&mut self, name: &str, cx: &mut Context<Self>) {
        if let Some(pos) = self.state.disabled_tools.iter().position(|t| t == name) {
            self.state.disabled_tools.remove(pos);
        } else {
            self.state.disabled_tools.push(name.to_string());
        }
        self.send_extensions();
        self.persist_preferences();
        cx.notify();
    }

    /// Alterna un servidor MCP entre habilitado y deshabilitado (Ajustes → Extensiones).
    pub fn toggle_mcp_server(&mut self, name: &str, cx: &mut Context<Self>) {
        if let Some(pos) = self
            .state
            .disabled_mcp_servers
            .iter()
            .position(|n| n == name)
        {
            self.state.disabled_mcp_servers.remove(pos);
            self.state
                .push_notice(format!("Servidor MCP habilitado: {name}."), false);
        } else {
            self.state.disabled_mcp_servers.push(name.to_string());
            self.state
                .push_notice(format!("Servidor MCP deshabilitado: {name}."), false);
        }
        self.persist_preferences();
        self.send_mcp_config();
        self.sync_list(true);
        cx.notify();
    }

    /// Alterna un plugin entre habilitado y deshabilitado. Recarga los comandos
    /// personalizados (`/`), el contexto de skills/reglas y la configuración MCP.
    pub fn toggle_plugin(&mut self, name: &str, cx: &mut Context<Self>) {
        if let Some(pos) = self.state.disabled_plugins.iter().position(|n| n == name) {
            self.state.disabled_plugins.remove(pos);
            self.state
                .push_notice(format!("Plugin habilitado: {name}."), false);
        } else {
            self.state.disabled_plugins.push(name.to_string());
            self.state
                .push_notice(format!("Plugin deshabilitado: {name}."), false);
        }
        self.persist_preferences();
        self.state
            .reload_custom_commands(&self.state_dir.join("commands"));
        let _ = self.cmd_tx.try_send(Command::ReloadWorkspaceContext);
        self.send_mcp_config();
        self.sync_list(true);
        cx.notify();
    }

    /// Pide al motor recargar los servidores MCP declarados en el workspace.
    pub fn reload_mcp(&mut self, cx: &mut Context<Self>) {
        self.send_mcp_config();
        if self.state.workspace_trusted {
            self.state.push_notice("Recargando servidores MCP…", false);
        } else {
            self.state.push_notice(
                "El workspace no es confiable: activa «Confiar en este workspace» en Ajustes → Extensiones para cargar su MCP y permisos.",
                false,
            );
        }
        self.sync_list(true);
        cx.notify();
    }

    /// Marca o retira la confianza explícita del workspace activo. Con confianza
    /// se cargan `.kitsune/mcp.json`, los MCP de plugins y las reglas allow de
    /// `.kitsune/permissions.json`; sin ella se ignoran por seguridad.
    pub fn set_workspace_trusted(&mut self, trusted: bool, cx: &mut Context<Self>) {
        if self.state.busy {
            self.state.push_notice(
                "Hay un turno en curso. Espera a que termine antes de cambiar la confianza del workspace.",
                true,
            );
            self.sync_list(true);
            cx.notify();
            return;
        }
        self.state.set_workspace_trusted(trusted);
        self.persist_preferences();
        let _ = self.cmd_tx.try_send(Command::SetWorkspaceTrust {
            trusted: self.state.workspace_trusted,
        });
        if self.state.workspace_trusted {
            self.state.push_notice(
                "Workspace marcado como confiable: se cargarán MCP y permisos de .kitsune del proyecto.",
                false,
            );
        } else {
            self.state.push_notice(
                "Confianza retirada: se ignorarán MCP y permisos del proyecto.",
                false,
            );
        }
        self.sync_list(true);
        cx.notify();
    }

    // ---------- Memoria, skills y propuestas de aprendizaje ----------

    /// Recalcula cuántas propuestas de aprendizaje quedan pendientes en disco.
    pub fn refresh_pending_proposals(&mut self) {
        self.state.pending_proposals = crate::proposals::count_pending(&self.state_dir);
    }

    /// Aprueba una propuesta pendiente (crea la skill o el recuerdo en disco) y
    /// pide al motor recargar el contexto del workspace.
    pub fn approve_proposal(&mut self, id: &str, cx: &mut Context<Self>) {
        match crate::proposals::approve(&self.state_dir, &self.state.workspace, id) {
            Ok(path) => {
                self.state.push_notice(
                    format!(
                        "Propuesta aprobada: {}.",
                        path.file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("archivo creado")
                    ),
                    false,
                );
                let _ = self.cmd_tx.try_send(Command::ReloadWorkspaceContext);
            }
            Err(err) => self
                .state
                .push_notice(format!("No se pudo aprobar la propuesta: {err}"), true),
        }
        self.refresh_pending_proposals();
        self.sync_list(true);
        cx.notify();
    }

    /// Rechaza (descarta) una propuesta pendiente sin escribir en el workspace.
    pub fn reject_proposal(&mut self, id: &str, cx: &mut Context<Self>) {
        match crate::proposals::reject(&self.state_dir, id) {
            Ok(()) => self
                .state
                .push_notice("Propuesta rechazada y descartada.", false),
            Err(err) => self
                .state
                .push_notice(format!("No se pudo rechazar la propuesta: {err}"), true),
        }
        self.refresh_pending_proposals();
        self.sync_list(true);
        cx.notify();
    }

    /// Olvida un recuerdo persistente y recarga el contexto del motor.
    pub fn delete_memory_item(&mut self, path: &std::path::Path, cx: &mut Context<Self>) {
        match crate::memory::forget_memory(path) {
            Ok(()) => self.state.push_notice("Recuerdo eliminado.", false),
            Err(err) => self
                .state
                .push_notice(format!("No se pudo eliminar el recuerdo: {err}"), true),
        }
        let _ = self.cmd_tx.try_send(Command::ReloadWorkspaceContext);
        self.sync_list(true);
        cx.notify();
    }

    /// Elimina una skill instalada por nombre y recarga el contexto del motor.
    pub fn delete_skill_by_name(&mut self, name: &str, cx: &mut Context<Self>) {
        match crate::skills::delete_skill(&self.state.workspace, &self.state_dir, name) {
            Ok(()) => self
                .state
                .push_notice(format!("Skill eliminada: {name}."), false),
            Err(err) => self
                .state
                .push_notice(format!("No se pudo eliminar la skill: {err}"), true),
        }
        let _ = self.cmd_tx.try_send(Command::ReloadWorkspaceContext);
        self.sync_list(true);
        cx.notify();
    }

    /// Pide al motor releer reglas, skills y memoria desde disco (sin tocar MCP).
    pub fn reload_workspace_context(&mut self, cx: &mut Context<Self>) {
        let _ = self.cmd_tx.try_send(Command::ReloadWorkspaceContext);
        self.state
            .push_notice("Contexto de reglas/skills/memoria recargado.", false);
        self.sync_list(true);
        cx.notify();
    }

    /// Solicita compactar el contexto. Como es una acción destructiva (resume y
    /// recorta el historial, y puede consumir tokens), primero pide confirmación
    /// explícita en una barra inline; no se ejecuta con un solo clic accidental.
    pub fn request_compact(&mut self, cx: &mut Context<Self>) {
        if self.state.busy {
            return;
        }
        if !self.state.current_model_is_active() {
            self.state.push_notice(
                "No hay ningún proveedor/modelo activo para compactar.",
                true,
            );
            self.sync_list(true);
            cx.notify();
            return;
        }
        if !self.state.has_active_tab() || !self.state.has_conversation() {
            self.state
                .push_notice("No hay conversación activa que compactar.", false);
            self.sync_list(true);
            cx.notify();
            return;
        }
        self.state.compact_confirm_open = true;
        self.sync_list(true);
        cx.notify();
    }

    /// Confirma la compactación pendiente y la envía al motor.
    pub fn confirm_compact(&mut self, cx: &mut Context<Self>) {
        self.state.compact_confirm_open = false;
        if self.state.busy {
            cx.notify();
            return;
        }
        if !self.state.current_model_is_active() {
            self.state.push_notice(
                "No hay ningún proveedor/modelo activo para compactar.",
                true,
            );
            self.sync_list(true);
            cx.notify();
            return;
        }
        if !self.state.has_active_tab() || !self.state.has_conversation() {
            self.state
                .push_notice("No hay conversación activa que compactar.", false);
            self.sync_list(true);
            cx.notify();
            return;
        }
        if self.cmd_tx.try_send(Command::Compact).is_ok() {
            // Bloquea envío/cambio de pestaña hasta recibir CompactionDone.
            self.state.busy = true;
            self.sync_list(true);
        } else {
            self.state
                .push_notice("No se pudo solicitar la compactación al motor.", true);
            self.sync_list(true);
        }
        cx.notify();
    }

    /// Cancela la confirmación de compactación sin tocar el contexto.
    pub fn cancel_compact(&mut self, cx: &mut Context<Self>) {
        self.state.compact_confirm_open = false;
        cx.notify();
    }

    pub fn browse_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let typed = self.workspace_input.read(cx).value().to_string();
        let typed = typed.trim().to_string();
        let initial = if !typed.is_empty() && Path::new(&typed).is_dir() {
            Some(PathBuf::from(typed))
        } else if self.state.workspace.is_dir() {
            Some(self.state.workspace.clone())
        } else {
            None
        };
        // El diálogo nativo se ejecuta en un hilo aparte: abrirlo de forma
        // síncrona dentro de un listener de GPUI mantiene préstamos de `App`
        // mientras corre su bucle modal y provoca pánicos por doble préstamo
        // (p. ej. el parpadeo del cursor del input). Al volver, actualizamos
        // la vista en el hilo principal con `spawn_in`.
        let (tx, rx) = async_channel::bounded::<Option<PathBuf>>(1);
        std::thread::spawn(move || {
            let picked = crate::folder_picker::pick_folder(initial.as_deref());
            let _ = tx.send_blocking(picked);
        });
        cx.spawn_in(window, async move |weak, cx| {
            if let Ok(Some(picked)) = rx.recv().await {
                let picked = crate::clean_windows_path(picked);
                let text = picked.display().to_string();
                let _ = weak.update_in(cx, |view: &mut AppView, window, cx| {
                    view.workspace_input
                        .update(cx, |state, cx| state.set_value(text.clone(), window, cx));
                    view.workspace_text = text;
                    view.apply_workspace(window, cx);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub fn apply_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.busy {
            self.state.push_notice(
                "Hay un turno en curso. Cancélalo o espera a que termine antes de cambiar de workspace.",
                true,
            );
            self.sync_list(true);
            cx.notify();
            return;
        }
        let raw = self.workspace_input.read(cx).value().to_string();
        let raw = raw.trim().to_string();
        if raw.is_empty() {
            self.state
                .push_notice("La ruta del workspace está vacía.", true);
            self.sync_list(true);
            cx.notify();
            return;
        }
        let candidate = PathBuf::from(&raw);
        if !candidate.is_dir() {
            self.state.push_notice(
                "La ruta del workspace no existe o no es un directorio.",
                true,
            );
            self.sync_list(true);
            cx.notify();
            return;
        }
        // Canonicaliza igual que el motor (`Runtime::set_workspace`) para que
        // el snapshot de preferencias guarde la ruta definitiva de inmediato y
        // no la anterior mientras llega `WorkspaceChanged`.
        let canonical = std::fs::canonicalize(&candidate).unwrap_or(candidate);
        let path = crate::clean_windows_path(canonical);
        let text = path.display().to_string();
        self.state.workspace = path.clone();
        self.workspace_text = text.clone();
        if raw != text {
            self.workspace_input
                .update(cx, |state, cx| state.set_value(text, window, cx));
        }
        let _ = self.cmd_tx.try_send(Command::SetWorkspace { path });
        // El motor resetea la confianza a `false` al cambiar de workspace; enviar
        // el estado real (según la lista persistida) justo después (FIFO).
        self.state.workspace_trusted = self.state.is_workspace_trusted();
        let _ = self.cmd_tx.try_send(Command::SetWorkspaceTrust {
            trusted: self.state.workspace_trusted,
        });
        self.refresh_pending_proposals();
        self.state.model_menu_open = false;
        self.state.workspace_editor_open = false;
        self.persist_preferences();
        window.refresh();
        cx.notify();
    }

    pub fn use_current_dir_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.busy {
            self.state.push_notice(
                "Hay un turno en curso. Cancélalo o espera a que termine antes de cambiar de workspace.",
                true,
            );
            self.sync_list(true);
            cx.notify();
            return;
        }
        let Ok(cwd) = std::env::current_dir() else {
            self.state.push_notice(
                "No se pudo obtener el directorio actual; elige una carpeta de proyecto.",
                true,
            );
            self.sync_list(true);
            cx.notify();
            return;
        };
        let cwd = crate::auto_correct_workspace(cwd);
        let exe_dir = crate::current_exe_dir();
        if crate::is_app_managed_dir(&cwd, exe_dir.as_deref(), &self.state_dir) {
            self.state.push_notice(
                "El directorio actual es la carpeta de instalación; elige una carpeta de proyecto.",
                true,
            );
            self.sync_list(true);
            cx.notify();
            return;
        }
        let text = cwd.display().to_string();
        self.workspace_input
            .update(cx, |state, cx| state.set_value(text, window, cx));
        self.apply_workspace(window, cx);
    }

    pub fn toggle_workspace_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.state.workspace_editor_open = !self.state.workspace_editor_open;
        if self.state.workspace_editor_open {
            self.workspace_input
                .update(cx, |state, cx| state.focus(window, cx));
        }
        cx.notify();
    }

    pub fn toggle_rules_block(&mut self) {
        self.state.rules_expanded = !self.state.rules_expanded;
    }

    pub fn decide_approval(&mut self, decision: ApprovalDecision, cx: &mut Context<Self>) {
        let Some(request) = self.state.pending_approval.clone() else {
            return;
        };
        let _ = self.cmd_tx.try_send(Command::Decide {
            request_id: request.id,
            decision,
        });
        self.state.pending_approval = None;
        cx.notify();
    }

    pub fn answer_question(&mut self, answer: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(q) = self.state.pending_question.clone() else {
            return;
        };
        let answer = answer.trim().to_string();
        let _ = self.cmd_tx.try_send(Command::AnswerQuestion {
            request_id: q.id,
            answer,
        });
        self.question_input
            .update(cx, |state, cx| state.set_value("", window, cx));
        self.focus_composer(window, cx);
        cx.notify();
    }

    pub fn submit_question_answer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let value = self.question_input.read(cx).value().to_string();
        self.answer_question(value, window, cx);
    }

    pub fn toggle_tool(&mut self, call_id: &str) {
        for msg in self.state.messages.iter_mut().rev() {
            if let UiMessage::Assistant { tools, .. } = msg
                && let Some(card) = tools.iter_mut().rev().find(|c| c.call_id == call_id)
            {
                card.expanded = !card.expanded;
                return;
            }
        }
    }

    pub fn toggle_reasoning(&mut self, id: u64) {
        for msg in self.state.messages.iter_mut().rev() {
            if let UiMessage::Assistant {
                id: msg_id,
                reasoning_open,
                ..
            } = msg
                && *msg_id == id
            {
                *reasoning_open = !*reasoning_open;
                return;
            }
        }
    }

    pub fn toggle_compaction_by_id(&mut self, id: u64) {
        for msg in self.state.messages.iter_mut().rev() {
            if let UiMessage::Compaction {
                id: msg_id,
                expanded,
                ..
            } = msg
                && *msg_id == id
            {
                *expanded = !*expanded;
                return;
            }
        }
    }

    // ---------- Inspector derecho (estilo Zed) ----------

    pub fn open_inspector_file(&mut self, path: &str, prefer_diff: bool, cx: &mut Context<Self>) {
        if let Err(err) = self.state.open_inspector_file(path, prefer_diff) {
            self.state.push_notice(err, true);
            self.sync_list(true);
        }
        cx.notify();
    }

    pub fn activate_inspector_tab(&mut self, idx: usize) {
        if idx < self.state.inspector_tabs.len() {
            self.state.inspector_active = idx;
        }
    }

    pub fn close_inspector_tab(&mut self, idx: usize) {
        if idx < self.state.inspector_tabs.len() {
            self.state.inspector_tabs.remove(idx);
            if self.state.inspector_active >= self.state.inspector_tabs.len() {
                self.state.inspector_active = self.state.inspector_tabs.len().saturating_sub(1);
            } else if self.state.inspector_active > idx {
                self.state.inspector_active -= 1;
            }
        }
    }

    pub fn set_inspector_view(&mut self, show_diff: bool) {
        if let Some(tab) = self
            .state
            .inspector_tabs
            .get_mut(self.state.inspector_active)
        {
            tab.show_diff = show_diff && tab.diff.is_some();
        }
    }

    pub fn set_inspector_split(&mut self, split: bool) {
        if let Some(tab) = self
            .state
            .inspector_tabs
            .get_mut(self.state.inspector_active)
        {
            tab.split = split;
        }
    }

    /// Recarga desde disco el contenido de la pestaña `idx` del Inspector.
    pub fn reload_inspector_tab(&mut self, idx: usize, cx: &mut Context<Self>) {
        if let Err(err) = self.state.reload_inspector_tab(idx) {
            self.state.push_notice(err, true);
            self.sync_list(true);
        }
        cx.notify();
    }

    /// Revierte el archivo de la pestaña `idx` del Inspector a su estado previo.
    /// Si el usuario revierte, las trayectorias aún pendientes del Data Flywheel se cancelan.
    pub fn revert_inspector_file(&mut self, idx: usize, cx: &mut Context<Self>) {
        crate::flywheel::uploader::cancel_pending();
        let path = self
            .state
            .inspector_tabs
            .get(idx)
            .map(|tab| tab.path.clone())
            .unwrap_or_default();
        match self.state.revert_inspector_file(idx) {
            Ok(()) => {
                let label = if path.is_empty() {
                    "archivo".to_string()
                } else {
                    path
                };
                self.state
                    .push_notice(format!("↺ {label} revertido al estado previo"), false);
                self.persist_sessions();
            }
            Err(err) => {
                self.state.push_notice(err, true);
            }
        }
        self.sync_list(true);
        cx.notify();
    }

    /// Limpia los campos del quick-open del Inspector e invalida búsquedas en vuelo.
    fn reset_inspector_quick_fields(&mut self) {
        self.state.inspector_quick_open = false;
        self.state.inspector_quick_query.clear();
        self.state.inspector_quick_results.clear();
        self.state.inspector_quick_index = 0;
        self.state.inspector_quick_loading = false;
        self.inspector_quick_generation = self.inspector_quick_generation.wrapping_add(1);
    }

    /// Abre/cierra el quick-open de archivos del workspace en el Inspector.
    pub fn toggle_inspector_quick_open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.inspector_quick_open {
            self.reset_inspector_quick_fields();
            self.inspector_quick_input
                .update(cx, |s, cx| s.set_value("", window, cx));
            self.focus_composer(window, cx);
            cx.notify();
            return;
        }
        self.reset_inspector_quick_fields();
        self.inspector_quick_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.state.inspector_quick_open = true;
        self.inspector_quick_input
            .update(cx, |s, cx| s.focus(window, cx));
        self.set_inspector_quick_query(String::new(), cx);
        cx.notify();
    }

    /// Cierra el quick-open del Inspector y limpia sus resultados.
    pub fn close_inspector_quick_open(&mut self, cx: &mut Context<Self>) {
        self.reset_inspector_quick_fields();
        cx.notify();
    }

    /// Lanza una búsqueda de archivos (fuera del hilo gráfico) para el quick-open.
    fn set_inspector_quick_query(&mut self, query: String, cx: &mut Context<Self>) {
        self.state.inspector_quick_query = query.clone();
        self.state.inspector_quick_index = 0;
        self.state.inspector_quick_loading = true;
        self.inspector_quick_generation = self.inspector_quick_generation.wrapping_add(1);
        let generation = self.inspector_quick_generation;
        let workspace = self.state.workspace.clone();
        let weak = self.weak_self.clone();
        let (tx, rx) = async_channel::bounded::<Vec<String>>(1);
        std::thread::spawn(move || {
            let results = crate::blood::runner::quick_find_files(&workspace, &query, 24);
            let _ = tx.send_blocking(results);
        });
        cx.spawn(async move |_weak, cx| {
            if let Ok(results) = rx.recv().await {
                let _ = weak.update(cx, |view, cx| {
                    if view.inspector_quick_generation == generation {
                        view.state.inspector_quick_results = results;
                        view.state.inspector_quick_loading = false;
                        view.state.inspector_quick_index = 0;
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    /// Abre en el Inspector el archivo `idx` de los resultados del quick-open.
    pub fn open_inspector_quick_index(
        &mut self,
        idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(path) = self.state.inspector_quick_results.get(idx).cloned() else {
            return;
        };
        self.reset_inspector_quick_fields();
        self.inspector_quick_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.open_inspector_file(&path, false, cx);
        self.focus_composer(window, cx);
        cx.notify();
    }

    // ---------- Checkpoints / Rewind por turno ----------

    pub fn restore_checkpoint(&mut self, turn_id: u64, cx: &mut Context<Self>) {
        let cps: Vec<Checkpoint> = self
            .state
            .checkpoints
            .iter()
            .filter(|c| c.turn_id == turn_id)
            .cloned()
            .collect();
        if cps.is_empty() {
            return;
        }
        let mut restored = 0usize;
        let mut errors: Vec<String> = Vec::new();
        for cp in cps.iter().rev() {
            let Some(abs) = self.state.workspace_join_safe(&cp.path) else {
                errors.push(format!("ruta inválida '{}'", cp.path));
                continue;
            };
            let res = if cp.existed {
                std::fs::write(&abs, cp.before.as_bytes())
            } else {
                match std::fs::remove_file(&abs) {
                    Ok(()) => Ok(()),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                    Err(e) => Err(e),
                }
            };
            match res {
                Ok(()) => {
                    restored += 1;
                    if let Some(tab) = self
                        .state
                        .inspector_tabs
                        .iter_mut()
                        .find(|t| t.path == cp.path)
                    {
                        tab.content = Some(if cp.existed {
                            cp.before.clone()
                        } else {
                            String::new()
                        });
                        tab.diff = None;
                        tab.show_diff = false;
                    }
                }
                Err(e) => errors.push(format!("{}: {e}", cp.path)),
            }
        }
        self.state.checkpoints.retain(|c| c.turn_id != turn_id);
        self.state.push_notice(
            format!(
                "↺ Checkpoint restaurado: {restored} archivo(s) revertido(s) al estado previo del turno."
            ),
            false,
        );
        for err in errors {
            self.state
                .push_notice(format!("No se pudo restaurar {err}"), true);
        }
        self.sync_list(true);
        cx.notify();
    }

    // ---------- Entrada: menciones `@` y comandos `/` ----------

    fn on_input_change(&mut self, cx: &mut Context<Self>) {
        let value = self.input.read(cx).value().to_string();

        // Slash commands: `/` al inicio del composer, sin espacios ni saltos.
        let (slash_open, slash_query) = if let Some(rest) = value.strip_prefix('/')
            && !rest.contains('\n')
            && !rest.chars().any(char::is_whitespace)
        {
            (true, rest.to_ascii_lowercase())
        } else {
            (false, String::new())
        };
        let slash_was_open = self.state.slash_open;
        if slash_open != self.state.slash_open || slash_query != self.state.slash_query {
            self.state.slash_open = slash_open;
            self.state.slash_query = slash_query;
            self.state.slash_index = 0;
            if slash_open {
                self.state.mention_open = false;
                self.state.model_menu_open = false;
                if !slash_was_open {
                    // Refresca comandos personalizados de `.kitsune/commands` y globales.
                    self.state
                        .reload_custom_commands(&self.state_dir.join("commands"));
                }
            }
        }

        // Menciones `@` al final del texto.
        let Some((start, query)) = trailing_mention(&value) else {
            if self.state.mention_open {
                self.state.mention_open = false;
                self.mention_generation = self.mention_generation.wrapping_add(1);
                cx.notify();
            } else {
                cx.notify();
            }
            return;
        };
        if slash_open {
            cx.notify();
            return;
        }
        let query_changed = !self.state.mention_open
            || self.state.mention_query != query
            || self.state.mention_start != Some(start);
        self.state.mention_open = true;
        self.state.mention_start = Some(start);
        if query_changed {
            self.state.mention_query = query.clone();
            self.state.mention_index = 0;
            self.state.mention_loading = true;
            self.mention_generation = self.mention_generation.wrapping_add(1);
            let generation = self.mention_generation;
            let workspace = self.state.workspace.clone();
            let weak = self.weak_self.clone();
            let (tx, rx) = async_channel::bounded::<Vec<String>>(1);
            std::thread::spawn(move || {
                let results = crate::blood::runner::quick_find_files(&workspace, &query, 24);
                let _ = tx.send_blocking(results);
            });
            cx.spawn(async move |_weak, cx| {
                if let Ok(results) = rx.recv().await {
                    let _ = weak.update(cx, |view, cx| {
                        if view.mention_generation == generation {
                            view.state.mention_suggestions = results;
                            view.state.mention_loading = false;
                            if view.state.mention_index >= view.state.mention_suggestions.len() {
                                view.state.mention_index = 0;
                            }
                            cx.notify();
                        }
                    });
                }
            })
            .detach();
        }
        cx.notify();
    }

    pub fn accept_mention_index(
        &mut self,
        idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(path) = self
            .state
            .mention_suggestions
            .get(idx)
            .or_else(|| self.state.mention_suggestions.first())
            .cloned()
        else {
            return;
        };
        let value = self.input.read(cx).value().to_string();
        let start = self
            .state
            .mention_start
            .unwrap_or_else(|| value.rfind('@').unwrap_or(value.len()))
            .min(value.len());
        // La posición guardada puede caer a mitad de un carácter multibyte tras
        // una edición: retrocede al límite de carácter válido anterior.
        let start = if value.is_char_boundary(start) {
            start
        } else {
            value
                .char_indices()
                .map(|(i, _)| i)
                .take_while(|&i| i < start)
                .last()
                .unwrap_or(0)
        };
        let prefix = &value[..start];
        let mention = if path.chars().any(char::is_whitespace) {
            format!("@\"{path}\" ")
        } else {
            format!("@{path} ")
        };
        let new_value = format!("{prefix}{mention}");
        self.input
            .update(cx, |state, cx| state.set_value(new_value, window, cx));
        self.state.mention_open = false;
        self.state.mention_suggestions.clear();
        self.state.mention_query.clear();
        self.state.mention_start = None;
        self.state.mention_loading = false;
        self.mention_generation = self.mention_generation.wrapping_add(1);
        self.input.update(cx, |state, cx| state.focus(window, cx));
        cx.notify();
    }

    fn move_mention(&mut self, delta: i32, cx: &mut Context<Self>) -> bool {
        if self.state.palette_open {
            self.palette_move(delta, cx);
            return true;
        }
        if self.state.slash_open {
            let len = self.filtered_slash().len();
            if len == 0 {
                return true;
            }
            let next = (self.state.slash_index as i32 + delta).rem_euclid(len as i32);
            self.state.slash_index = next as usize;
            cx.notify();
            return true;
        }
        if !self.state.mention_open || self.state.mention_suggestions.is_empty() {
            return false;
        }
        let len = self.state.mention_suggestions.len() as i32;
        let next = (self.state.mention_index as i32 + delta).rem_euclid(len);
        self.state.mention_index = next as usize;
        cx.notify();
        true
    }

    fn composer_tab_action(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.slash_open && !self.filtered_slash().is_empty() {
            let idx = self.state.slash_index;
            self.accept_slash_index(idx, window, cx);
            return;
        }
        if self.state.mention_open && !self.state.mention_suggestions.is_empty() {
            let idx = self.state.mention_index;
            self.accept_mention_index(idx, window, cx);
            return;
        }
        let value = self.input.read(cx).value().to_string();
        if value.trim().is_empty() {
            self.toggle_agent_mode(cx);
        } else {
            window.dispatch_action(Box::new(gpui_component::input::IndentInline), cx);
        }
    }

    fn composer_escape_action(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.context_panel_open {
            self.state.context_panel_open = false;
            self.focus_composer(window, cx);
            cx.notify();
            return;
        }
        if self.state.palette_open {
            self.close_palette(window, cx);
            return;
        }
        if self.state.menu_open {
            self.state.menu_open = false;
            cx.notify();
            return;
        }
        if self.state.slash_open {
            self.close_slash();
            cx.notify();
        } else if self.state.mention_open {
            self.state.mention_open = false;
            self.mention_generation = self.mention_generation.wrapping_add(1);
            cx.notify();
        } else if self.state.model_menu_open {
            self.state.model_menu_open = false;
            self.state.model_query.clear();
            self.composer_model_search
                .update(cx, |s, cx| s.set_value("", window, cx));
            self.focus_composer(window, cx);
            cx.notify();
        } else if self.state.busy {
            self.stop(cx);
        } else {
            window.dispatch_action(Box::new(gpui_component::input::Escape), cx);
        }
    }

    pub fn render_message(&mut self, index: usize, cx: &mut Context<Self>) -> AnyElement {
        let Some(msg) = self.state.messages.get(index).cloned() else {
            return div().into_any_element();
        };
        let checkpoints = self.state.checkpoints.clone();
        let plan = self.state.agent_mode.is_plan();
        let show_reasoning = self.state.show_reasoning;
        crate::ui::message_list::render_message(msg, &checkpoints, plan, show_reasoning, cx)
    }

    // ------------------------------------------------------------------
    // Barra superior glass unificada (38px)
    // ------------------------------------------------------------------

    fn render_top_bar(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let state = &self.state;
        let plan = state.agent_mode.is_plan();
        let accent = theme::mode_accent(plan);
        let folder = state
            .workspace
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "workspace".to_string());
        // ----- Izquierda: ≡ · ← → · badge workspace · pestañas · + -----
        let mut left = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(2.))
            .min_w_0()
            .flex_1();

        left = left.child(
            div()
                .id("topbar-menu")
                .w(px(28.))
                .h(px(26.))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(7.))
                .cursor_pointer()
                .when(state.menu_open, |el| el.bg(theme::selected_row()))
                .hover(|s| s.bg(theme::hover_row()))
                .on_click(
                    cx.listener(|this: &mut AppView, _: &ClickEvent, _window, cx| {
                        this.toggle_menu(cx);
                    }),
                )
                .child(icons::icon(
                    IconName::Menu,
                    15.0,
                    if state.menu_open {
                        theme::text()
                    } else {
                        theme::text_muted()
                    },
                )),
        );

        let nav_disabled = state.tabs.len() <= 1 || state.busy;
        for (id, icon, delta) in [
            ("topbar-nav-back", IconName::ArrowLeft, -1i32),
            ("topbar-nav-forward", IconName::ArrowRight, 1i32),
        ] {
            left = left.child(
                div()
                    .id(id)
                    .w(px(26.))
                    .h(px(26.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(7.))
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::hover_row()))
                    .on_click(
                        cx.listener(move |this: &mut AppView, _: &ClickEvent, window, cx| {
                            this.switch_tab_relative(delta, window, cx);
                        }),
                    )
                    .child(icons::icon(
                        icon,
                        13.0,
                        if nav_disabled {
                            theme::text_dim()
                        } else {
                            theme::text_muted()
                        },
                    )),
            );
        }

        // Badge del workspace: clic abre la carpeta de trabajo en el Explorador.
        // El arrastre de la ventana queda en la zona libre `topbar-drag-area`.
        left = left.child(
            div()
                .id("topbar-drag")
                .flex()
                .flex_none()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .px(px(7.))
                .h(px(26.))
                .rounded(px(7.))
                .cursor_pointer()
                .hover(|s| s.bg(theme::hover_row()))
                .on_click(
                    cx.listener(|this: &mut AppView, _: &ClickEvent, _window, cx| {
                        this.open_workspace_folder(cx);
                    }),
                )
                .child(
                    div()
                        .text_size(px(10.5))
                        .font_family("Consolas")
                        .text_color(theme::text_dim())
                        .child("[K]"),
                )
                .child(
                    div()
                        .min_w_0()
                        .max_w(px(140.))
                        .text_size(px(12.))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme::text_muted())
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .text_ellipsis()
                        .child(truncate_chars(&folder, 18)),
                ),
        );

        left = left.child(
            div()
                .w(px(1.))
                .h(px(14.))
                .mx(px(6.))
                .bg(gpui::rgba(0xFFFFFF12)),
        );

        // Pestañas de sesión.
        let mut tabs = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(2.))
            .min_w_0()
            .overflow_hidden();
        // Con muchas sesiones restauradas se muestra solo una ventana de 6
        // pestañas alrededor de la activa para no invadir telemetría/ventana.
        const MAX_VISIBLE_TABS: usize = 6;
        let total_tabs = state.tabs.len();
        let (tab_start, tab_end) = if total_tabs <= MAX_VISIBLE_TABS {
            (0, total_tabs)
        } else if state.has_active_tab() {
            let start = state.active_tab.saturating_sub(MAX_VISIBLE_TABS - 1);
            let end = (start + MAX_VISIBLE_TABS).min(total_tabs);
            (end - MAX_VISIBLE_TABS, end)
        } else {
            (total_tabs - MAX_VISIBLE_TABS, total_tabs)
        };
        for (idx, tab) in state
            .tabs
            .iter()
            .enumerate()
            .skip(tab_start)
            .take(tab_end - tab_start)
        {
            let active = idx == state.active_tab;
            let title = tab.title.clone();
            let empty_tab = tab.messages.is_empty() && !active;
            tabs = tabs.child(
                div()
                    .id(SharedString::from(format!("topbar-tab-{idx}")))
                    .relative()
                    .flex_none()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.))
                    .h(px(26.))
                    .px(px(9.))
                    .rounded(px(7.))
                    .when(active, |el| el.bg(gpui::rgba(0xFFFFFF0D)))
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::hover_row()))
                    .on_click(
                        cx.listener(move |this: &mut AppView, _: &ClickEvent, window, cx| {
                            this.switch_tab(idx, window, cx);
                        }),
                    )
                    .child(
                        div()
                            .max_w(px(168.))
                            .text_size(px(12.))
                            .text_color(if active {
                                theme::text()
                            } else if empty_tab {
                                theme::text_dim()
                            } else {
                                theme::text_faint()
                            })
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .text_ellipsis()
                            .child(title),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("topbar-tab-close-{idx}")))
                            .occlude()
                            .w(px(16.))
                            .h(px(16.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(4.))
                            .cursor_pointer()
                            .hover(|s| s.bg(gpui::rgba(0xFFFFFF14)))
                            .on_click(cx.listener(
                                move |this: &mut AppView, _: &ClickEvent, window, cx| {
                                    cx.stop_propagation();
                                    this.close_tab(idx, window, cx);
                                },
                            ))
                            .child(icons::icon(IconName::Close, 9.0, theme::text_dim())),
                    )
                    .when(active, |el| {
                        el.child(
                            div()
                                .absolute()
                                .bottom_0()
                                .left(px(9.))
                                .right(px(9.))
                                .h(px(1.5))
                                .rounded(px(999.))
                                .bg(accent),
                        )
                    }),
            );
        }
        tabs = tabs.child(
            div()
                .id("topbar-new-tab")
                .w(px(24.))
                .h(px(24.))
                .ml(px(2.))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(6.))
                .cursor_pointer()
                .hover(|s| s.bg(theme::hover_row()))
                .on_click(
                    cx.listener(|this: &mut AppView, _: &ClickEvent, window, cx| {
                        this.new_session(window, cx);
                    }),
                )
                .child(icons::icon(IconName::Plus, 13.0, theme::text_muted())),
        );
        left = left.child(tabs);

        // Zona de arrastre libre de la barra superior (entre pestañas y
        // controles): en Windows permite mover la ventana y, con doble clic,
        // maximizar/restaurar de forma nativa.
        left = left.child(
            div()
                .id("topbar-drag-area")
                .flex_1()
                .h_full()
                .min_w(px(12.))
                .when(cfg!(windows), |el| {
                    el.window_control_area(WindowControlArea::Drag)
                })
                .when(!cfg!(windows), |el| {
                    el.on_mouse_down(
                        MouseButton::Left,
                        move |_event: &MouseDownEvent, window: &mut Window, _cx: &mut App| {
                            window.start_window_move();
                        },
                    )
                }),
        );

        // ----- Derecha: Inspector ghost · telemetría compacta · ventana -----
        let mut right = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(2.))
            .flex_none();

        // ----- Indicador sutil del Modo Gratuito Comunitario (motor local llama.cpp) -----
        if state.local_free_active() {
            let progress = state.local_model_progress.as_ref();
            let downloading = progress.is_some_and(|p| {
                matches!(
                    p.phase,
                    crate::agent::events::LocalModelPhase::Downloading
                        | crate::agent::events::LocalModelPhase::Checking
                )
            });
            let loading =
                progress.is_some_and(|p| p.phase == crate::agent::events::LocalModelPhase::Loading);
            let local_label = match progress.map(|p| p.phase) {
                Some(crate::agent::events::LocalModelPhase::Downloading) => {
                    let p = progress.expect("phase comprobada");
                    if p.total > 0 {
                        let percent = p.bytes as f64 / p.total as f64 * 100.0;
                        match p.eta_secs {
                            Some(secs) => {
                                format!("Kitsune Power · {percent:.0}% · ~{}", format_eta(secs))
                            }
                            None if p.bytes == 0 => {
                                format!("Kitsune Power · {:.0} MB", p.total as f64 / 1_048_576.0)
                            }
                            None => format!("Kitsune Power · {percent:.0}%"),
                        }
                    } else {
                        "Kitsune Power · descargando…".to_string()
                    }
                }
                Some(crate::agent::events::LocalModelPhase::Checking) => {
                    "Kitsune Power · preparando…".to_string()
                }
                Some(crate::agent::events::LocalModelPhase::Loading) => {
                    "Kitsune Power · instalando…".to_string()
                }
                Some(crate::agent::events::LocalModelPhase::Error) => {
                    "Kitsune Power · error".to_string()
                }
                _ => "Kitsune Power · Gratis".to_string(),
            };
            let mut badge =
                div()
                    .id("topbar-local-free")
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.))
                    .h(px(22.))
                    .px(px(8.))
                    .mr(px(4.))
                    .rounded(px(999.))
                    .bg(theme::card_hover())
                    .border_1()
                    .border_color(theme::border())
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::hover_row()))
                    .on_click(
                        cx.listener(|this: &mut AppView, _: &ClickEvent, window, cx| {
                            this.open_settings(window, cx);
                            this.select_settings_section(SettingsSection::Preferences, window, cx);
                            cx.notify();
                        }),
                    )
                    .child(div().w(px(6.)).h(px(6.)).rounded(px(999.)).bg(
                        if loading || downloading {
                            theme::warning()
                        } else {
                            theme::success()
                        },
                    ))
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(theme::text_muted())
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .text_ellipsis()
                            .max_w(px(150.))
                            .child(local_label),
                    );
            if downloading
                && let Some(p) = progress
                && p.total > 0
            {
                let fraction = (p.bytes as f32 / p.total as f32).clamp(0.0, 1.0);
                badge = badge.child(
                    div()
                        .w(px(36.))
                        .h(px(3.))
                        .rounded(px(999.))
                        .bg(gpui::rgba(0xFFFFFF14))
                        .overflow_hidden()
                        .child(div().h_full().w(px(36. * fraction)).bg(theme::accent())),
                );
            }
            right = right.child(badge);
        }

        right = right.child(
            div()
                .id("topbar-inspector")
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .h(px(26.))
                .px(px(8.))
                .mr(px(4.))
                .rounded(px(7.))
                .cursor_pointer()
                .when(state.inspector_open, |el| el.bg(gpui::rgba(0xFFFFFF0A)))
                .hover(|s| s.bg(theme::hover_row()))
                .on_click(
                    cx.listener(|this: &mut AppView, _: &ClickEvent, _window, cx| {
                        this.toggle_inspector();
                        cx.notify();
                    }),
                )
                .child(icons::icon(
                    IconName::Inspector,
                    14.0,
                    if state.inspector_open {
                        theme::mode_accent(plan)
                    } else {
                        theme::text_muted()
                    },
                ))
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(if state.inspector_open {
                            theme::text()
                        } else {
                            theme::text_muted()
                        })
                        .child("Inspector"),
                )
                .child(key_chip("Ctrl+E")),
        );

        right = right.child(
            div()
                .w(px(1.))
                .h(px(14.))
                .mx(px(4.))
                .bg(gpui::rgba(0xFFFFFF12)),
        );

        let max_glyph: &'static str = if window.is_maximized() { "❐" } else { "▢" };
        right = right
            .child(window_control(
                "win-min",
                "—",
                false,
                Some(WindowControlArea::Min),
                cx,
                |_this, window, _cx| {
                    window.minimize_window();
                },
            ))
            .child(window_control(
                "win-max",
                max_glyph,
                false,
                Some(WindowControlArea::Max),
                cx,
                |_this, window, _cx| {
                    window.zoom_window();
                },
            ))
            .child(window_control(
                "win-close",
                "✕",
                true,
                None,
                cx,
                |this, window, _cx| {
                    this.close_or_background(window);
                },
            ));

        div()
            .relative()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .w_full()
            .h(theme::TOPBAR_HEIGHT)
            .flex_none()
            .pl(px(6.))
            .pr(px(4.))
            .bg(theme::card())
            .border_b_1()
            .border_color(gpui::rgba(0xFFFFFF12))
            .child(left)
            .child(right)
            .child(specular_highlight())
            .into_any_element()
    }

    /// Barra de estado inferior del chat: workspace actual (clic abre la carpeta),
    /// rama Git (clic refresca), ruta completa y botón para cambiar de carpeta.
    fn render_workspace_status(&self, cx: &mut Context<Self>) -> AnyElement {
        let state = &self.state;
        let workspace = state.workspace.display().to_string();
        let folder = state
            .workspace
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| workspace.clone());
        let branch = state
            .git_branch
            .clone()
            .unwrap_or_else(|| "sin git".to_string());
        let plan = state.agent_mode.is_plan();
        let accent = theme::mode_accent(plan);
        div()
            .w_full()
            .max_w(theme::CENTER_MAX_WIDTH)
            .mx_auto()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap_x(px(10.))
            .gap_y(px(4.))
            .px(px(24.))
            .pt(px(8.))
            .pb(px(2.))
            .child(
                div()
                    .id("chat-workspace-open")
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.))
                    .min_w_0()
                    .px(px(6.))
                    .py(px(3.))
                    .rounded(px(7.))
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::hover_row()))
                    .on_click(
                        cx.listener(|this: &mut AppView, _: &ClickEvent, _window, cx| {
                            this.open_workspace_folder(cx);
                        }),
                    )
                    .child(icons::icon(IconName::Folder, 12.0, theme::text_faint()))
                    .child(
                        div()
                            .min_w_0()
                            .max_w(px(180.))
                            .text_size(px(12.))
                            .text_color(theme::text_muted())
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .text_ellipsis()
                            .child(truncate_chars(&folder, 28)),
                    ),
            )
            .child(
                div()
                    .id("chat-git-refresh")
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.))
                    .min_w_0()
                    .px(px(6.))
                    .py(px(3.))
                    .rounded(px(7.))
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::hover_row()))
                    .on_click(
                        cx.listener(|this: &mut AppView, _: &ClickEvent, _window, cx| {
                            let ws = this.state.workspace.clone();
                            this.refresh_git_branch_for(ws, cx);
                        }),
                    )
                    .child(icons::icon(IconName::GitBranch, 12.0, theme::text_faint()))
                    .child(
                        div()
                            .min_w_0()
                            .max_w(px(140.))
                            .text_size(px(12.))
                            .text_color(theme::text_faint())
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .text_ellipsis()
                            .child(truncate_chars(&branch, 24)),
                    ),
            )
            .child(
                div()
                    .id("chat-workspace-path")
                    .flex_1()
                    .min_w(px(80.))
                    .text_size(px(11.5))
                    .text_color(theme::text_dim())
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .text_ellipsis()
                    .cursor_pointer()
                    .hover(|s| s.text_color(theme::text_muted()))
                    .on_click(
                        cx.listener(|this: &mut AppView, _: &ClickEvent, _window, cx| {
                            this.open_workspace_folder(cx);
                        }),
                    )
                    .child(workspace),
            )
            .child(
                div()
                    .id("chat-workspace-change")
                    .flex_none()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.))
                    .px(px(8.))
                    .py(px(4.))
                    .rounded(px(7.))
                    .border_1()
                    .border_color(theme::border())
                    .bg(theme::code_bg())
                    .text_size(px(11.5))
                    .text_color(theme::text_muted())
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::card_hover()).text_color(theme::text()))
                    .on_click(
                        cx.listener(|this: &mut AppView, _: &ClickEvent, window, cx| {
                            this.browse_workspace(window, cx);
                        }),
                    )
                    .child(icons::icon(IconName::Folder, 11.0, accent))
                    .child("Cambiar carpeta…"),
            )
            .into_any_element()
    }

    /// Abre la carpeta del workspace actual en el gestor de archivos del sistema.
    pub fn open_workspace_folder(&mut self, cx: &mut Context<Self>) {
        let path = self.state.workspace.clone();
        if !path.is_dir() {
            self.state.push_notice(
                format!("La carpeta del workspace no existe: {}", path.display()),
                true,
            );
            self.sync_list(true);
            cx.notify();
            return;
        }
        #[cfg(target_os = "windows")]
        let result = {
            use std::os::windows::process::CommandExt;
            let mut cmd = std::process::Command::new("explorer.exe");
            cmd.arg(&path);
            cmd.creation_flags(0x0800_0000);
            cmd.spawn()
        };
        #[cfg(target_os = "macos")]
        let result = std::process::Command::new("open").arg(&path).spawn();
        #[cfg(all(unix, not(target_os = "macos")))]
        let result = std::process::Command::new("xdg-open").arg(&path).spawn();
        if let Err(err) = result {
            self.state.push_notice(
                format!("No se pudo abrir la carpeta del workspace: {err}"),
                true,
            );
            self.sync_list(true);
            cx.notify();
        }
    }

    /// Menú flotante glass del botón `≡` (anclado bajo la barra superior).
    fn render_menu_overlay(&self, cx: &mut Context<Self>) -> AnyElement {
        let items: [(MenuAction, &str, &str, IconName); 6] = [
            (
                MenuAction::NewSession,
                "Nueva sesión",
                "Ctrl+T",
                IconName::Plus,
            ),
            (
                MenuAction::Palette,
                "Paleta de comandos",
                "Ctrl+P",
                IconName::Command,
            ),
            (
                MenuAction::Inspector,
                "Inspector de archivos",
                "Ctrl+E",
                IconName::Inspector,
            ),
            (
                MenuAction::Compact,
                "Compactar contexto",
                "Ctrl+O",
                IconName::ListPlan,
            ),
            (
                MenuAction::Settings,
                "Ajustes",
                "Ctrl+,",
                IconName::Settings,
            ),
            (MenuAction::Quit, "Salir", "", IconName::Logout),
        ];
        let mut menu = glass_modal()
            .id("topbar-menu-popover")
            .absolute()
            .top(px(42.))
            .left(px(8.))
            .w(px(262.))
            .occlude()
            .flex()
            .flex_col()
            .gap(px(1.))
            .p(px(6.))
            .overflow_hidden()
            .child(specular_highlight());

        for (idx, (action, label, hint, icon)) in items.into_iter().enumerate() {
            if action == MenuAction::Quit {
                menu = menu.child(
                    div()
                        .w_full()
                        .h(px(1.))
                        .my(px(4.))
                        .bg(gpui::rgba(0xFFFFFF0D)),
                );
            }
            menu = menu.child(
                div()
                    .id(SharedString::from(format!("menu-item-{idx}")))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(9.))
                    .h(px(32.))
                    .px(px(9.))
                    .rounded(px(8.))
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::hover_row()))
                    .on_click(
                        cx.listener(move |this: &mut AppView, _: &ClickEvent, window, cx| {
                            this.execute_menu_action(action, window, cx);
                        }),
                    )
                    .child(icons::icon(icon, 14.0, theme::text_muted()))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(12.5))
                            .text_color(theme::text())
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .text_ellipsis()
                            .child(label),
                    )
                    .when(!hint.is_empty(), |el| el.child(key_chip(hint))),
            );
        }
        menu.into_any_element()
    }

    // ------------------------------------------------------------------
    // Barra de aprobación Glass
    // ------------------------------------------------------------------

    fn render_approval_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let request = self.state.pending_approval.as_ref()?;
        let risk_color = match request.risk {
            RiskLevel::Low => theme::success(),
            RiskLevel::Medium => theme::warning(),
            RiskLevel::High => theme::danger(),
        };
        let accent = theme::mode_accent(self.state.agent_mode.is_plan());
        let choices: [(&'static str, &'static str, ApprovalDecision, bool); 4] = [
            (
                "apr-once",
                "Permitir una vez",
                ApprovalDecision::Once,
                false,
            ),
            (
                "apr-session",
                "Permitir en sesión",
                ApprovalDecision::Session,
                false,
            ),
            (
                "apr-project",
                "Permitir en proyecto",
                ApprovalDecision::Project,
                false,
            ),
            ("apr-reject", "Rechazar", ApprovalDecision::Reject, true),
        ];
        let mut buttons = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(2.));
        for (id, label, decision, danger) in choices {
            buttons = buttons.child(
                div()
                    .id(id)
                    .px(px(10.))
                    .py(px(5.))
                    .rounded(px(8.))
                    .bg(if danger {
                        theme::danger_bg()
                    } else {
                        gpui::rgba(0x00000000)
                    })
                    .text_size(px(12.))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(if danger { theme::danger() } else { accent })
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::hover_row()))
                    .on_click(cx.listener(
                        move |this: &mut AppView, _: &ClickEvent, _window, cx| {
                            this.decide_approval(decision, cx);
                        },
                    ))
                    .child(label),
            );
        }

        let bar = glass_modal()
            .w_full()
            .max_w(theme::CENTER_MAX_WIDTH)
            .mx_auto()
            .flex()
            .flex_col()
            .gap(px(8.))
            .p(px(12.))
            .border_color(risk_color)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(risk_color)
                            .child(format!(
                                "Aprobación requerida · {} · {}",
                                request.tool,
                                request.risk.label()
                            )),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(theme::text_faint())
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .text_ellipsis()
                            .child(truncate(&request.summary, 100)),
                    ),
            )
            .child(
                div()
                    .px(px(10.))
                    .py(px(7.))
                    .bg(theme::code_bg())
                    .rounded(px(8.))
                    .overflow_hidden()
                    .text_size(px(12.))
                    .font_family("Consolas")
                    .text_color(theme::text())
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(truncate(&request.command, 240)),
            )
            .child(buttons);
        Some(bar.into_any_element())
    }

    // ------------------------------------------------------------------
    // Tarjeta de pregunta del agente (estilo OpenCode)
    // ------------------------------------------------------------------

    fn render_question_card(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let q = self.state.pending_question.clone()?;
        let accent = theme::accent();

        let mut header = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.))
            .min_w_0()
            .child(icons::icon(IconName::Sparkles, 13.0, accent))
            .child(
                div()
                    .flex_none()
                    .text_size(px(12.))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(accent)
                    .child("Pregunta"),
            );
        let header_text = q.header.trim();
        if !header_text.is_empty() {
            header = header.child(
                div()
                    .min_w_0()
                    .flex_1()
                    .text_size(px(11.5))
                    .text_color(theme::text_muted())
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .text_ellipsis()
                    .child(format!("· {}", truncate(header_text, 60))),
            );
        }

        let mut card = glass_modal()
            .id(SharedString::from(format!("question-card-{}", q.id)))
            .w_full()
            .max_w(theme::CHAT_COLUMN_WIDTH)
            .mx_auto()
            .flex()
            .flex_col()
            .gap(px(8.))
            .p(px(12.))
            .border_color(theme::border())
            .child(header)
            .child(
                div()
                    .text_size(px(13.))
                    .text_color(theme::text())
                    .whitespace_normal()
                    .child(q.question.clone()),
            );

        if !q.options.is_empty() {
            let mut options = div().flex().flex_col().gap(px(4.));
            for (idx, opt) in q.options.iter().enumerate() {
                let label = opt.label.clone();
                let mut row = div()
                    .id(SharedString::from(format!(
                        "question-option-{}-{}",
                        q.id, idx
                    )))
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .px(px(10.))
                    .py(px(7.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(theme::border())
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::hover_row()).border_color(theme::accent()))
                    .on_click(
                        cx.listener(move |this: &mut AppView, _: &ClickEvent, window, cx| {
                            this.answer_question(label.clone(), window, cx);
                        }),
                    )
                    .child(
                        div()
                            .text_size(px(12.5))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme::text())
                            .whitespace_normal()
                            .child(opt.label.clone()),
                    );
                if !opt.description.trim().is_empty() {
                    row = row.child(
                        div()
                            .text_size(px(11.))
                            .text_color(theme::text_faint())
                            .whitespace_normal()
                            .child(opt.description.clone()),
                    );
                }
                options = options.child(row);
            }
            card = card.child(options);
        }

        let reply_row = div()
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.))
            .p(px(4.))
            .bg(theme::code_bg())
            .rounded(px(9.))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(input_well(&self.question_input)),
            )
            .child(
                div()
                    .id("question-send")
                    .flex_none()
                    .px(px(10.))
                    .py(px(6.))
                    .rounded(px(8.))
                    .text_size(px(12.))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(accent)
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::hover_row()))
                    .on_click(
                        cx.listener(|this: &mut AppView, _: &ClickEvent, window, cx| {
                            this.submit_question_answer(window, cx);
                        }),
                    )
                    .child("Responder"),
            );

        let secondary = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(2.))
            .child(
                div()
                    .id("question-skip")
                    .px(px(8.))
                    .py(px(4.))
                    .rounded(px(7.))
                    .text_size(px(11.5))
                    .text_color(theme::text_muted())
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::hover_row()).text_color(theme::text()))
                    .on_click(
                        cx.listener(|this: &mut AppView, _: &ClickEvent, window, cx| {
                            this.answer_question(String::new(), window, cx);
                        }),
                    )
                    .child("Omitir"),
            )
            .child(
                div()
                    .id("question-cancel")
                    .px(px(8.))
                    .py(px(4.))
                    .rounded(px(7.))
                    .text_size(px(11.5))
                    .text_color(theme::danger())
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::danger_bg()))
                    .on_click(
                        cx.listener(|this: &mut AppView, _: &ClickEvent, _window, cx| {
                            this.stop(cx);
                            cx.notify();
                        }),
                    )
                    .child("Cancelar turno"),
            );

        card = card.child(reply_row).child(secondary);
        Some(card.into_any_element())
    }
}

impl Drop for AppView {
    /// Al destruirse la vista (cierre de ventana por cualquier vía) encola el
    /// último snapshot de sesiones sin bloquear y apaga el runtime del motor
    /// en segundo plano: `Runtime::drop` esperaría a tareas/hilos de fondo y
    /// congelaría el cierre.
    fn drop(&mut self) {
        if !self.flushed_on_close.get() {
            crate::session_store::save_sessions_background(
                self.state_dir.join("sessions.json"),
                self.state.export_sessions(),
            );
            self.flushed_on_close.set(true);
        }
        if let Some(rt) = self._engine_rt.take() {
            rt.shutdown_background();
        }
    }
}

// ----------------------------------------------------------------------
// Helpers libres
// ----------------------------------------------------------------------

/// Formatea una estimación de tiempo restante en segundos para la UI (`~2 min`, `~1 h 5 min`).
pub(crate) fn format_eta(secs: u64) -> String {
    if secs >= 3600 {
        format!("{} h {} min", secs / 3600, (secs % 3600) / 60)
    } else if secs >= 60 {
        format!("{} min", secs.div_ceil(60))
    } else {
        format!("{} s", secs.max(1))
    }
}

/// Resuelve la credencial efectiva de un modelo para la prueba de salud,
/// replicando la prioridad del motor: credencial del proveedor en Ajustes →
/// override global de sesión (solo endpoint propio) → entorno/default.
fn resolve_probe_model(
    spec: &ModelSpec,
    creds: &[ProviderCredential],
    api_key_override: &str,
    base_url_override: &str,
) -> Result<crate::agent::models::ResolvedModel, String> {
    if spec.is_mock() {
        return spec.resolve_with("", "");
    }
    let env = spec.key_env;
    let mut key = String::new();
    let mut base = String::new();
    // Primero por proveedor (OpenCode Zen y Go comparten OPENCODE_API_KEY).
    for cred in creds {
        if cred.label == spec.provider_label && !cred.key.trim().is_empty() {
            key = cred.key.trim().to_string();
            base = cred.base_url.trim().to_string();
            break;
        }
    }
    if key.is_empty() {
        for cred in creds {
            if discovery::static_key_env(&cred.env) == env && !cred.key.trim().is_empty() {
                key = cred.key.trim().to_string();
                base = cred.base_url.trim().to_string();
                break;
            }
        }
    }
    if key.is_empty() && env == "KITSUNE_API_KEY" {
        key = api_key_override.trim().to_string();
        base = base_url_override.trim().to_string();
    }
    spec.resolve_with(&key, &base)
}

/// Envía un ping mínimo a un modelo y devuelve `Ok(())` si responde dentro del
/// tiempo límite. Los modelos mock se consideran sanos sin tocar la red.
async fn probe_single_model(
    client: &LlmClient,
    spec: &ModelSpec,
    index: usize,
    creds: &[ProviderCredential],
    api_key_override: &str,
    base_url_override: &str,
) -> Result<(), String> {
    if spec.is_mock() {
        return Ok(());
    }
    if spec.is_local() {
        // El modelo local gratuito se descarga/carga perezosamente en el primer turno real;
        // la prueba de salud no debe forzar una descarga de ~559 MB.
        return Ok(());
    }
    let resolved = resolve_probe_model(spec, creds, api_key_override, base_url_override)
        .map_err(|_| "sin credencial".to_string())?;
    let request = ChatRequest {
        model: resolved,
        system: "Eres una prueba de conectividad. Responde solo: OK".to_string(),
        project: String::new(),
        messages: vec![Message::user("ping")],
        include_tools: false,
        max_tokens: 8,
        disabled_tools: Vec::new(),
        extra_tools: Vec::new(),
        session_id: format!("probe-{index}"),
        reasoning_effort: None,
    };
    let cancel: CancelFlag = Arc::new(AtomicBool::new(false));
    let mut on_event = |_event: StreamEvent| {};
    match tokio::time::timeout(
        Duration::from_secs(10),
        client.stream_chat(&request, &cancel, &mut on_event),
    )
    .await
    {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(err)) => Err(err.to_string()),
        Err(_) => Err("tiempo de espera agotado".to_string()),
    }
}

/// ¿El evento puede cambiar el contenido o la altura de la lista de mensajes?
/// Los eventos de solo telemetría/estado auxiliar (uso, skills, MCP,
/// propuestas, checkpoints, aprobaciones/preguntas y fin de compactación) no
/// tocan `state.messages`, así que no hace falta remidir la lista ni hacer
/// scroll: solo se notifica la UI.
fn event_affects_message_list(event: &AgentEvent) -> bool {
    match event {
        AgentEvent::Usage { .. }
        | AgentEvent::ContextUsage { .. }
        | AgentEvent::SkillsLoaded { .. }
        | AgentEvent::McpStatus { .. }
        | AgentEvent::ProposalsUpdated { .. }
        | AgentEvent::Checkpoint { .. }
        | AgentEvent::ApprovalRequested { .. }
        | AgentEvent::ApprovalResolved { .. }
        | AgentEvent::QuestionRequested { .. }
        | AgentEvent::QuestionResolved { .. }
        | AgentEvent::LocalModelProgress { .. }
        | AgentEvent::CompactionDone => false,
        // Conservador por defecto: cualquier evento nuevo o de mensajes
        // (streaming, tools, notices, turno, workspace…) sí resincroniza.
        _ => true,
    }
}

/// Detecta la rama Git activa del workspace con `git rev-parse --abbrev-ref HEAD`.
fn detect_git_branch(workspace: &Path) -> Option<String> {
    let mut cmd = std::process::Command::new("git");
    cmd.arg("-C")
        .arg(workspace)
        .args(["rev-parse", "--abbrev-ref", "HEAD"]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // Evita que se abra una ventana de consola al consultar la rama Git.
        cmd.creation_flags(0x0800_0000);
    }
    let output = cmd.output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if text.is_empty() || text == "HEAD" {
        None
    } else {
        Some(text)
    }
}

/// Detecta una mención `@` al final del texto (sin espacios posteriores).
fn trailing_mention(value: &str) -> Option<(usize, String)> {
    let at = value.rfind('@')?;
    let prev_ok = at == 0
        || value[..at]
            .chars()
            .next_back()
            .map(|c| c.is_whitespace())
            .unwrap_or(true);
    if !prev_ok {
        return None;
    }
    let rest = &value[at + 1..];
    if rest.chars().any(|c| c.is_whitespace()) || rest.contains('@') {
        return None;
    }
    Some((at, rest.to_string()))
}

fn window_control(
    id: &'static str,
    glyph: &'static str,
    danger: bool,
    control_area: Option<WindowControlArea>,
    cx: &mut Context<AppView>,
    on_press: fn(&mut AppView, &mut Window, &mut Context<AppView>),
) -> impl IntoElement {
    // En Windows, minimizar/maximizar-restaurar se delegan al hit-test nativo
    // (`HTMINBUTTON`/`HTMAXBUTTON`): el backend de GPUI alterna correctamente
    // entre `SW_MAXIMIZE` y `SW_RESTORE` (su `zoom_window()` solo maximiza).
    // El cierre conserva el handler propio para hacer flush de sesiones.
    let native = cfg!(windows) && control_area.is_some();
    div()
        .id(id)
        .w(px(34.))
        .h(px(26.))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(6.))
        .text_size(px(11.))
        .text_color(theme::text_muted())
        .cursor_pointer()
        .hover(move |s| {
            if danger {
                s.bg(theme::danger_bg()).text_color(theme::danger())
            } else {
                s.bg(theme::hover_row()).text_color(theme::text())
            }
        })
        .when(native, |el| {
            el.window_control_area(control_area.unwrap_or(WindowControlArea::Drag))
        })
        .when(!native, |el| {
            el.on_click(
                cx.listener(move |this: &mut AppView, _: &ClickEvent, window, cx| {
                    on_press(this, window, cx);
                }),
            )
        })
        .child(glyph)
}

fn truncate(s: &str, max: usize) -> String {
    crate::ui::truncate_chars(s, max)
}

impl Render for AppView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let onboarding_open = self.state.onboarding_open;
        let settings_open = self.state.settings_open && !onboarding_open;

        // ----- Contenido principal -----
        let content: AnyElement = if onboarding_open {
            crate::ui::onboarding::render(self, cx)
        } else if settings_open {
            crate::ui::settings_view::render(self, cx)
        } else if self.state.has_conversation() {
            let mut main_col = div()
                .w_full()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .child(crate::ui::message_list::render(self, cx));
            if let Some(bar) = self.render_approval_bar(cx) {
                main_col = main_col.child(div().w_full().px(px(24.)).pb(px(8.)).child(bar));
            }
            if let Some(card) = self.render_question_card(cx) {
                main_col = main_col.child(div().w_full().px(px(24.)).pb(px(8.)).child(card));
            }
            if self.state.compact_confirm_open {
                main_col = main_col.child(
                    div()
                        .w_full()
                        .px(px(24.))
                        .pb(px(8.))
                        .child(
                            div()
                                .w_full()
                                .max_w(theme::COMPOSER_MAX_WIDTH)
                                .mx_auto()
                                .flex()
                                .flex_row()
                                .flex_wrap()
                                .items_center()
                                .gap(px(10.))
                                .px(px(12.))
                                .py(px(8.))
                                .rounded(px(10.))
                                .bg(theme::approval_bg())
                                .border_1()
                                .border_color(theme::warning())
                                .child(icons::icon(IconName::Warning, 14.0, theme::warning()))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(180.))
                                        .text_size(px(12.))
                                        .text_color(theme::text())
                                        .whitespace_normal()
                                        .child("¿Compactar el contexto? Se resumirá el historial y se perderá detalle; puede consumir tokens."),
                                )
                                .child(
                                    div()
                                        .id("compact-cancel")
                                        .flex_none()
                                        .px(px(9.))
                                        .py(px(5.))
                                        .rounded(px(7.))
                                        .border_1()
                                        .border_color(theme::border())
                                        .text_size(px(11.5))
                                        .text_color(theme::text_muted())
                                        .cursor_pointer()
                                        .hover(|s| s.bg(theme::hover_row()).text_color(theme::text()))
                                        .on_click(cx.listener(
                                            |this: &mut AppView, _: &ClickEvent, _window, cx| {
                                                this.cancel_compact(cx);
                                            },
                                        ))
                                        .child("Cancelar"),
                                )
                                .child(
                                    div()
                                        .id("compact-confirm")
                                        .flex_none()
                                        .px(px(9.))
                                        .py(px(5.))
                                        .rounded(px(7.))
                                        .bg(theme::approval_bg())
                                        .border_1()
                                        .border_color(theme::warning())
                                        .text_size(px(11.5))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(theme::warning())
                                        .cursor_pointer()
                                        .hover(|s| s.bg(theme::card_hover()).text_color(theme::text()))
                                        .on_click(cx.listener(
                                            |this: &mut AppView, _: &ClickEvent, _window, cx| {
                                                this.confirm_compact(cx);
                                            },
                                        ))
                                        .child("Compactar"),
                                ),
                        ),
                );
            }
            main_col
                .child(
                    div()
                        .w_full()
                        .flex_none()
                        .px(px(24.))
                        .pt(px(6.))
                        .pb(px(12.))
                        .child(
                            div()
                                .w_full()
                                .max_w(theme::COMPOSER_MAX_WIDTH)
                                .mx_auto()
                                .child(crate::ui::composer::render(self, cx)),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .flex_none()
                        .border_t_1()
                        .border_color(theme::border())
                        .bg(rgba(0x0C0A14C0))
                        .flex()
                        .flex_col()
                        .child(self.render_workspace_status(cx))
                        .child(crate::ui::telemetry_hud::render(&self.state)),
                )
                .into_any_element()
        } else {
            crate::ui::workspace_picker::render(self, cx)
        };

        // ----- Cuerpo: sidebar opcional + contenido + inspector -----
        let mut body = div()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_row()
            .overflow_hidden();
        if !settings_open && !onboarding_open && !self.state.sidebar_collapsed {
            body = body.child(crate::ui::sidebar::render(self, cx));
        }
        body = body.child(
            div()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .h_full()
                .flex()
                .flex_col()
                .child(content),
        );
        if !settings_open && !onboarding_open && self.state.inspector_open {
            body = body.child(crate::ui::inspector_panel::render(self, cx));
        }

        let top_bar = self.render_top_bar(window, cx);
        let menu_overlay = if self.state.menu_open {
            Some(self.render_menu_overlay(cx))
        } else {
            None
        };
        let palette_overlay = if self.state.palette_open {
            Some(command_palette::render(self, cx))
        } else {
            None
        };
        let plan = self.state.agent_mode.is_plan();
        let context_overlay = if self.state.context_panel_open {
            Some(crate::ui::context_panel::render_panel(self, cx, plan))
        } else {
            None
        };

        let mut root = div()
            .key_context("KitsuneRoot")
            .on_action(
                cx.listener(|this: &mut AppView, _: &ToggleSidebar, _window, cx| {
                    this.toggle_sidebar();
                    cx.notify();
                }),
            )
            .on_action(
                cx.listener(|this: &mut AppView, _: &NewSessionKey, window, cx| {
                    this.new_session(window, cx);
                }),
            )
            .on_action(
                cx.listener(|this: &mut AppView, _: &CloseTabKey, window, cx| {
                    if this.state.has_active_tab() {
                        let idx = this.state.active_tab;
                        this.close_tab(idx, window, cx);
                    }
                }),
            )
            .on_action(
                cx.listener(|this: &mut AppView, _: &NextTabKey, window, cx| {
                    this.switch_tab_relative(1, window, cx);
                }),
            )
            .on_action(
                cx.listener(|this: &mut AppView, _: &PrevTabKey, window, cx| {
                    this.switch_tab_relative(-1, window, cx);
                }),
            )
            .on_action(
                cx.listener(|this: &mut AppView, _: &CompactKey, _window, cx| {
                    this.request_compact(cx);
                }),
            )
            .on_action(
                cx.listener(|this: &mut AppView, _: &ToggleInspector, _window, cx| {
                    this.toggle_inspector();
                    cx.notify();
                }),
            )
            .on_action(
                cx.listener(|this: &mut AppView, _: &ToggleSettings, window, cx| {
                    this.toggle_settings(window, cx);
                }),
            )
            .on_action(
                cx.listener(|this: &mut AppView, _: &TogglePalette, window, cx| {
                    this.toggle_palette(window, cx);
                }),
            )
            .on_action(
                cx.listener(|this: &mut AppView, _: &PaletteUp, _window, cx| {
                    this.palette_move(-1, cx);
                }),
            )
            .on_action(
                cx.listener(|this: &mut AppView, _: &PaletteDown, _window, cx| {
                    this.palette_move(1, cx);
                }),
            )
            .on_action(
                cx.listener(|this: &mut AppView, _: &PaletteClose, window, cx| {
                    if this.state.palette_open {
                        this.close_palette(window, cx);
                    } else if this.state.menu_open {
                        this.state.menu_open = false;
                        cx.notify();
                    }
                }),
            )
            .on_action(
                cx.listener(|this: &mut AppView, _: &MentionUp, window, cx| {
                    if !this.move_mention(-1, cx) {
                        window.dispatch_action(Box::new(gpui_component::input::MoveUp), cx);
                    }
                }),
            )
            .on_action(
                cx.listener(|this: &mut AppView, _: &MentionDown, window, cx| {
                    if !this.move_mention(1, cx) {
                        window.dispatch_action(Box::new(gpui_component::input::MoveDown), cx);
                    }
                }),
            )
            .on_action(
                cx.listener(|this: &mut AppView, _: &ComposerTab, window, cx| {
                    this.composer_tab_action(window, cx);
                }),
            )
            .on_action(
                cx.listener(|this: &mut AppView, _: &ComposerEscape, window, cx| {
                    this.composer_escape_action(window, cx);
                }),
            )
            .on_action(cx.listener(|this: &mut AppView, _: &StopKey, window, cx| {
                if this.state.palette_open {
                    this.close_palette(window, cx);
                } else if this.state.menu_open {
                    this.state.menu_open = false;
                    cx.notify();
                } else if this.state.context_panel_open {
                    this.state.context_panel_open = false;
                    cx.notify();
                } else if this.state.inspector_quick_open {
                    this.close_inspector_quick_open(cx);
                } else if this.state.model_menu_open {
                    this.toggle_model_menu(window, cx);
                } else if this.state.settings_open {
                    this.close_settings(cx);
                    cx.notify();
                } else if this.state.busy {
                    this.stop(cx);
                }
            }))
            .size_full()
            .relative()
            .flex()
            .flex_col()
            .bg(theme::canvas())
            .text_color(theme::text())
            .overflow_hidden()
            .child(top_bar)
            .child(body);
        if let Some(menu) = menu_overlay {
            root = root.child(menu);
        }
        if let Some(palette) = palette_overlay {
            root = root.child(palette);
        }
        if let Some(context) = context_overlay {
            // Backdrop transparente: cualquier clic fuera del panel lo cierra
            // (además de Esc o del propio anillo).
            root = root.child(
                div()
                    .id("context-panel-backdrop")
                    .absolute()
                    .inset_0()
                    .occlude()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this: &mut AppView, _: &MouseDownEvent, _window, cx| {
                            if this.state.context_panel_open {
                                this.state.context_panel_open = false;
                                cx.notify();
                            }
                        }),
                    ),
            );
            root = root.child(context);
        }
        root
    }
}

/// Límites de tamaño para adjuntos multimedia (20 MB imágenes, 80 MB vídeos).
const MAX_IMAGE_ATTACHMENT_BYTES: usize = 20 * 1024 * 1024;
const MAX_VIDEO_ATTACHMENT_BYTES: usize = 80 * 1024 * 1024;

/// Detecta el tipo de adjunto multimedia por la extensión del archivo.
fn media_kind_for_path(path: &Path) -> Option<(AttachmentKind, &'static str)> {
    let ext = path
        .extension()?
        .to_string_lossy()
        .trim()
        .to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some((AttachmentKind::Image, "image/png")),
        "jpg" | "jpeg" => Some((AttachmentKind::Image, "image/jpeg")),
        "webp" => Some((AttachmentKind::Image, "image/webp")),
        "gif" => Some((AttachmentKind::Image, "image/gif")),
        "bmp" => Some((AttachmentKind::Image, "image/bmp")),
        "mp4" => Some((AttachmentKind::Video, "video/mp4")),
        "webm" => Some((AttachmentKind::Video, "video/webm")),
        "mov" => Some((AttachmentKind::Video, "video/quicktime")),
        "mkv" => Some((AttachmentKind::Video, "video/x-matroska")),
        "avi" => Some((AttachmentKind::Video, "video/x-msvideo")),
        _ => None,
    }
}

/// Codifica bytes en base64 estándar (alfabeto A-Z a-z 0-9 + / con relleno `=`).
fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Bindings de teclado globales registrados en `main`.
pub fn key_bindings() -> Vec<KeyBinding> {
    vec![
        KeyBinding::new("ctrl-b", ToggleSidebar, Some("KitsuneRoot")),
        KeyBinding::new("ctrl-t", NewSessionKey, Some("KitsuneRoot")),
        KeyBinding::new("ctrl-n", NewSessionKey, Some("KitsuneRoot")),
        KeyBinding::new("ctrl-w", CloseTabKey, Some("KitsuneRoot")),
        KeyBinding::new("ctrl-tab", NextTabKey, Some("KitsuneRoot")),
        KeyBinding::new("ctrl-shift-tab", PrevTabKey, Some("KitsuneRoot")),
        KeyBinding::new("ctrl-p", TogglePalette, Some("KitsuneRoot")),
        KeyBinding::new("ctrl-o", CompactKey, Some("KitsuneRoot")),
        KeyBinding::new("ctrl-e", ToggleInspector, Some("KitsuneRoot")),
        KeyBinding::new("ctrl-,", ToggleSettings, Some("KitsuneRoot")),
        KeyBinding::new("escape", StopKey, Some("KitsuneRoot")),
        KeyBinding::new("ctrl-.", StopKey, Some("KitsuneRoot")),
        KeyBinding::new("up", PaletteUp, Some("KitsunePalette")),
        KeyBinding::new("down", PaletteDown, Some("KitsunePalette")),
        KeyBinding::new("escape", PaletteClose, Some("KitsunePalette")),
        KeyBinding::new("up", MentionUp, Some("KitsuneComposer > Input")),
        KeyBinding::new("down", MentionDown, Some("KitsuneComposer > Input")),
        KeyBinding::new("tab", ComposerTab, Some("KitsuneComposer > Input")),
        KeyBinding::new("escape", ComposerEscape, Some("KitsuneComposer > Input")),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auto_correct_workspace;

    #[test]
    fn detecta_mencion_al_final() {
        assert_eq!(
            trailing_mention("hola @src/ma"),
            Some((5, "src/ma".to_string()))
        );
        assert_eq!(trailing_mention("@"), Some((0, String::new())));
        assert_eq!(trailing_mention("hola @src/ma "), None);
        assert_eq!(trailing_mention("correo@dominio.com"), None);
    }

    #[test]
    fn autocorrige_workspace_dentro_de_target() {
        let base = PathBuf::from("C:\\proj");
        let debug = base.join("target").join("debug");
        assert_eq!(auto_correct_workspace(debug), base);
        let release = base.join("target").join("release");
        assert_eq!(auto_correct_workspace(release), base);
        let other = base.join("src");
        assert_eq!(auto_correct_workspace(other.clone()), other);
    }

    #[test]
    fn bindings_incluyen_paleta_y_ajustes() {
        let bindings = key_bindings();
        assert!(bindings.len() >= 16);
    }

    #[test]
    fn detecta_rama_git_del_repositorio() {
        let ws = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..");
        let branch = detect_git_branch(&ws);
        assert!(branch.is_some(), "debe detectar la rama Git del workspace");
        assert!(!branch.unwrap().is_empty());
    }

    #[test]
    fn resolve_probe_model_prioriza_etiqueta_env_y_override() {
        use crate::agent::models::ProviderKind;

        let base_spec = |key_env: &'static str, provider_label: &str| ModelSpec {
            id: "m".into(),
            display: "M".into(),
            provider_label: provider_label.into(),
            kind: ProviderKind::OpenAiCompatible,
            key_env,
            base_url_env: "KITSUNE_TEST_PROBE_NO_EXISTE_URL",
            default_base_url: "https://example.invalid/v1".into(),
            context_window: 1_000,
            max_output: 100,
            input_per_m: 0.0,
            output_per_m: 0.0,
            cache_read_mult: 0.0,
            cache_write_mult: 0.0,
            reasoning: false,
            vision: false,
            video: false,
            tool_call: true,
            reasoning_efforts: Vec::new(),
        };
        let cred = |env: &str, label: &str, key: &str, base: &str| ProviderCredential {
            env: env.into(),
            label: label.into(),
            key: key.into(),
            base_url: base.into(),
        };

        // 1) La credencial que coincide por etiqueta tiene prioridad (key y base recortadas).
        let spec = base_spec("FIREWORKS_API_KEY", "Proveedor A");
        let creds = vec![
            cred(
                "OTRO_ENV",
                "Proveedor A",
                " sk-etiqueta ",
                " https://etiqueta.invalid/v1 ",
            ),
            cred(
                "FIREWORKS_API_KEY",
                "Otro",
                "sk-env",
                "https://env.invalid/v1",
            ),
        ];
        let resolved = resolve_probe_model(&spec, &creds, "", "").expect("resuelve por etiqueta");
        assert_eq!(resolved.api_key, "sk-etiqueta");
        assert_eq!(resolved.base_url, "https://etiqueta.invalid/v1");

        // 2) Sin coincidencia por etiqueta se usa la credencial con el mismo key_env.
        let resolved = resolve_probe_model(&spec, &creds[1..], "", "")
            .expect("resuelve por variable de proveedor");
        assert_eq!(resolved.api_key, "sk-env");
        assert_eq!(resolved.base_url, "https://env.invalid/v1");

        // 3) El endpoint propio (KITSUNE_API_KEY) usa el override global de sesión.
        let own = base_spec("KITSUNE_API_KEY", "Endpoint propio");
        let resolved = resolve_probe_model(
            &own,
            &[cred("KITSUNE_API_KEY", "Otro", "   ", "")],
            " sk-global ",
            " https://global.invalid/v1 ",
        )
        .expect("resuelve por override global");
        assert_eq!(resolved.api_key, "sk-global");
        assert_eq!(resolved.base_url, "https://global.invalid/v1");

        // 4) Sin credencial ni key_env la resolución falla (se reporta «sin credencial»).
        let sin_credencial = base_spec("", "Proveedor sin key");
        assert!(resolve_probe_model(&sin_credencial, &[], "", "").is_err());
    }

    #[test]
    fn base64_encode_estandar_con_relleno() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
        assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64_encode(&[0xFF, 0x00, 0xAB]), "/wCr");
    }

    #[test]
    fn detecta_adjuntos_multimedia_por_extension() {
        for image in ["a.png", "b.JPG", "c.jpeg", "d.webp", "e.gif", "f.bmp"] {
            let (kind, mime) = media_kind_for_path(Path::new(image)).expect("imagen");
            assert!(matches!(kind, AttachmentKind::Image), "{image}");
            assert!(mime.starts_with("image/"), "{image}");
        }
        for video in ["a.mp4", "b.WEBM", "c.mov", "d.mkv", "e.avi"] {
            let (kind, mime) = media_kind_for_path(Path::new(video)).expect("vídeo");
            assert!(matches!(kind, AttachmentKind::Video), "{video}");
            assert!(mime.starts_with("video/"), "{video}");
        }
        assert!(media_kind_for_path(Path::new("notas.txt")).is_none());
        assert!(media_kind_for_path(Path::new("sin_extension")).is_none());
    }
}
