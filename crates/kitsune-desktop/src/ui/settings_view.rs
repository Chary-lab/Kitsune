//! Vista dedicada de Ajustes estilo OpenCode Desktop (`Ctrl+,`): dos columnas
//! (navegación de 210px + contenido de 960px máximo) con tarjetas glass,
//! divisores de 1px y controles reales conectados al motor.

use gpui::{
    AnyElement, ClickEvent, Context, Div, Entity, IntoElement, ParentElement, Rgba, SharedString,
    Styled, Window, div, prelude::*, px,
};
use gpui_component::input::{Input, InputState};

use crate::agent::events::{AutonomyMode, CredentialSource, credential_connection_ex};
use crate::agent::models::ProviderKind;
use crate::agent::roles::{AgentBehavior, SubagentProfile, SubagentRole};
use crate::app::AppView;
use crate::blood::registry::{self, ToolCategory};
use crate::state::{ProviderDiscoveryStatus, SettingsSection};
use crate::theme;
use crate::ui::icons::{self, IconName};
use crate::ui::{
    format_tokens, input_well, key_chip, row_divider, setting_row, specular_highlight,
    truncate_chars,
};

pub fn render(view: &AppView, cx: &mut Context<AppView>) -> AnyElement {
    let state = &view.state;
    let plan = state.agent_mode.is_plan();
    let accent = theme::mode_accent(plan);
    let query = state.settings_search.trim().to_string();
    let sections: Vec<SettingsSection> = if query.is_empty() {
        vec![state.settings_section]
    } else {
        // Si la búsqueda coincide con algún modelo/proveedor activo visible
        // (o con los ocultos si el toggle de Ajustes → Modelos está activo),
        // incluye también esa sección.
        let active_models_match = !state.settings_model_groups_filtered(&query).is_empty();
        SettingsSection::ALL
            .into_iter()
            .filter(|s| s.matches(&query) || (*s == SettingsSection::Models && active_models_match))
            .collect()
    };

    // ---------------- Columna izquierda (210px) ----------------
    let back = div()
        .id("settings-back")
        .flex()
        .flex_row()
        .items_center()
        .gap(px(7.))
        .w_full()
        .px(px(8.))
        .py(px(7.))
        .rounded(px(8.))
        .cursor_pointer()
        .hover(|s| s.bg(theme::hover_row()))
        .on_click(
            cx.listener(|this: &mut AppView, _: &ClickEvent, _window, cx| {
                this.close_settings(cx);
            }),
        )
        .child(icons::icon(IconName::ArrowLeft, 13.0, theme::text_muted()))
        .child(
            div()
                .text_size(px(12.5))
                .text_color(theme::text_muted())
                .child("Volver a la aplicación"),
        );

    let search_box = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.))
        .w_full()
        .px(px(9.))
        .py(px(6.))
        .rounded(px(9.))
        .bg(theme::code_bg())
        .child(icons::icon(IconName::Search, 13.0, theme::text_dim()))
        .child(
            div().flex_1().min_w_0().child(
                Input::new(&view.settings_search_input)
                    .appearance(false)
                    .bordered(false)
                    .w_full(),
            ),
        );

    let mut nav = div().flex().flex_col().gap(px(2.)).w_full();
    for section in SettingsSection::ALL {
        let active = query.is_empty() && section == state.settings_section;
        let mut item = div()
            .id(SharedString::from(format!("settings-nav-{:?}", section)))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(9.))
            .w_full()
            .min_w_0()
            .px(px(9.))
            .py(px(7.))
            .rounded(px(8.))
            .when(active, |el| el.bg(theme::selected_row()))
            .cursor_pointer()
            .hover(|s| s.bg(theme::hover_row()))
            .on_click(
                cx.listener(move |this: &mut AppView, _: &ClickEvent, window, cx| {
                    this.select_settings_section(section, window, cx);
                }),
            )
            .child(icons::icon(
                section_icon(section),
                14.0,
                if active { accent } else { theme::text_faint() },
            ))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(12.5))
                    .text_color(if active {
                        theme::text()
                    } else {
                        theme::text_muted()
                    })
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .text_ellipsis()
                    .child(section.label()),
            );
        // Badge discreto de propuestas pendientes en «Memoria y aprendizaje».
        if section == SettingsSection::Memory && state.pending_proposals > 0 {
            item = item.child(
                div()
                    .flex_none()
                    .px(px(5.))
                    .py(px(1.))
                    .rounded(px(4.))
                    .bg(theme::approval_bg())
                    .font_family("Consolas")
                    .text_size(px(9.5))
                    .text_color(theme::warning())
                    .whitespace_nowrap()
                    .child(format!("{} pendiente(s)", state.pending_proposals)),
            );
        }
        nav = nav.child(item);
    }

    let left_col = div()
        .w(theme::SETTINGS_NAV_WIDTH)
        .flex_none()
        .flex()
        .flex_col()
        .gap(px(12.))
        .child(back)
        .child(search_box)
        .child(nav)
        .child(
            div()
                .pt(px(8.))
                .text_size(px(11.))
                .text_color(theme::text_dim())
                .child(format!(
                    "Kitsune v{} · GPUI + Blood",
                    env!("CARGO_PKG_VERSION")
                )),
        );

    // ---------------- Columna derecha ----------------
    let mut right_col = div().flex_1().min_w_0().flex().flex_col().gap(px(14.));

    right_col = right_col.child(
        div()
            .flex()
            .flex_row()
            .items_baseline()
            .justify_between()
            .gap(px(12.))
            .px(px(2.))
            .child(
                div()
                    .text_size(px(20.))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(theme::text())
                    .child(if query.is_empty() {
                        state.settings_section.label().to_string()
                    } else {
                        format!("Resultados para «{}»", truncate_chars(&query, 32))
                    }),
            )
            .child(
                div()
                    .text_size(px(11.5))
                    .text_color(theme::text_faint())
                    .child("Los cambios se aplican en caliente al motor"),
            ),
    );

    if sections.is_empty() {
        right_col = right_col.child(
            div()
                .w_full()
                .px(px(16.))
                .py(px(28.))
                .rounded(theme::RADIUS_CARD)
                .bg(theme::card())
                .border_1()
                .border_color(theme::border())
                .text_size(px(12.5))
                .text_color(theme::text_faint())
                .child("Ninguna sección de Ajustes coincide con la búsqueda."),
        );
    }

    for section in sections {
        right_col = right_col.child(render_section(section, view, cx));
    }

    // ---------------- Layout de dos columnas ----------------
    div()
        .relative()
        .w_full()
        .h_full()
        .flex()
        .flex_col()
        .overflow_hidden()
        .child(
            div()
                .absolute()
                .top(px(-180.))
                .right(px(-120.))
                .w(px(460.))
                .h(px(460.))
                .rounded(px(999.))
                .bg(gpui::rgba(0xFF365E0A)),
        )
        .child(
            div()
                .id("settings-scroll")
                .relative()
                .size_full()
                .overflow_y_scroll()
                .px(px(24.))
                .py(px(22.))
                .child(
                    div()
                        .w_full()
                        .max_w(theme::SETTINGS_MAX_WIDTH)
                        .mx_auto()
                        .flex()
                        .flex_row()
                        .items_start()
                        .gap(px(28.))
                        .child(left_col)
                        .child(right_col),
                ),
        )
        .into_any_element()
}

fn section_icon(section: SettingsSection) -> IconName {
    match section {
        SettingsSection::Preferences => IconName::Sliders,
        SettingsSection::Behavior => IconName::Zap,
        SettingsSection::Appearance => IconName::Palette,
        SettingsSection::Providers => IconName::Key,
        SettingsSection::Models => IconName::Bot,
        SettingsSection::Roles => IconName::Layers,
        SettingsSection::Extensions => IconName::Sparkles,
        SettingsSection::Memory => IconName::Sparkles,
        SettingsSection::Shortcuts => IconName::Command,
    }
}

fn render_section(
    section: SettingsSection,
    view: &AppView,
    cx: &mut Context<AppView>,
) -> AnyElement {
    let accent = theme::mode_accent(view.state.agent_mode.is_plan());
    let (subtitle, rows): (&str, Vec<AnyElement>) = match section {
        SettingsSection::Preferences => (
            "Workspace, modo de trabajo, autonomía y límites del motor.",
            preferences_rows(view, cx),
        ),
        SettingsSection::Behavior => (
            "Cómo trabaja el agente: equilibrio, respuestas directas, análisis exhaustivo o iniciativa proactiva.",
            behavior_rows(view, cx),
        ),
        SettingsSection::Appearance => (
            "Cristal ahumado sobre MicaBackdrop / Blur y paneles visibles.",
            appearance_rows(view, cx),
        ),
        SettingsSection::Providers => (
            r"Conecta API keys por proveedor (se guardan localmente en %USERPROFILE%\.kitsune\preferences.json, o en KITSUNE_HOME) o usa sus variables de entorno, y descubre sus modelos disponibles.",
            providers_rows(view, cx),
        ),
        SettingsSection::Models => (
            "Modelos de proveedores con API activa: busca por nombre o proveedor y revisa ventana de contexto, precio y disponibilidad.",
            models_rows(view, cx),
        ),
        SettingsSection::Roles => (
            "Perfil (Rápido / Equilibrado / Inteligente) o modelo explícito para el sub-agente `spawn_subagent`.",
            roles_rows(view, cx),
        ),
        SettingsSection::Extensions => (
            "Activa o desactiva AGENTS.md, SKILL.md, herramientas Blood, servidores MCP y plugins. Los servidores MCP y las reglas allow de .kitsune solo se cargan si el workspace es confiable. MCP: herramientas externas mcp__servidor__tool (preguntan aprobación en Ask; bloqueadas en PLAN). Plugins: comandos /, skills y servidores MCP declarativos.",
            extensions_rows(view, cx),
        ),
        SettingsSection::Memory => (
            "Propuestas de aprendizaje, memoria persistente y skills instaladas.",
            memory_rows(view, cx),
        ),
        SettingsSection::Shortcuts => (
            "Atajos globales activos en toda la aplicación.",
            shortcuts_rows(),
        ),
    };
    section_card(
        section.label(),
        subtitle,
        section_icon(section),
        accent,
        rows,
    )
}

fn section_card(
    title: &str,
    subtitle: &str,
    icon: IconName,
    accent: Rgba,
    rows: Vec<AnyElement>,
) -> AnyElement {
    let mut col = div()
        .relative()
        .w_full()
        .flex()
        .flex_col()
        .rounded(theme::RADIUS_CARD)
        .bg(theme::card())
        .border_1()
        .border_color(theme::border())
        .overflow_hidden()
        .child(specular_highlight())
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(10.))
                .px(px(16.))
                .py(px(13.))
                .child(
                    div()
                        .w(px(28.))
                        .h(px(28.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(8.))
                        .bg(gpui::rgba(0xFFFFFF07))
                        .child(icons::icon(icon, 14.0, accent)),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .min_w_0()
                        .child(
                            div()
                                .text_size(px(14.))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme::text())
                                .child(title.to_string()),
                        )
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(theme::text_faint())
                                .whitespace_normal()
                                .child(subtitle.to_string()),
                        ),
                ),
        );
    col = col.child(row_divider());
    for (idx, row) in rows.into_iter().enumerate() {
        if idx > 0 {
            col = col.child(row_divider());
        }
        col = col.child(row);
    }
    col.into_any_element()
}

// ===========================================================================
// Comportamiento del agente
// ===========================================================================

fn behavior_rows(view: &AppView, cx: &mut Context<AppView>) -> Vec<AnyElement> {
    let state = &view.state;
    let accent = theme::mode_accent(state.agent_mode.is_plan());
    let mut rows: Vec<AnyElement> = Vec::new();

    rows.push(
        div()
            .flex()
            .flex_col()
            .gap(px(4.))
            .w_full()
            .px(px(16.))
            .py(px(12.))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .child(icons::icon(IconName::Zap, 14.0, accent))
                    .child(
                        div()
                            .text_size(px(12.5))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme::text())
                            .child("Estilo de trabajo del agente"),
                    ),
            )
            .child(
                div()
                    .text_size(px(11.5))
                    .text_color(theme::text_faint())
                    .whitespace_normal()
                    .child("Se inyecta en el prompt de sistema del motor y se aplica en el siguiente turno. No cambia permisos ni salvaguardas (PLAN/BUILD, PolicyGate)."),
            )
            .into_any_element(),
    );

    for (idx, behavior) in AgentBehavior::ALL.into_iter().enumerate() {
        let active = state.agent_behavior == behavior;
        rows.push(
            div()
                .id(SharedString::from(format!("settings-behavior-{idx}")))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(10.))
                .w_full()
                .px(px(16.))
                .py(px(10.))
                .cursor_pointer()
                .when(active, |el| el.bg(theme::selected_row()))
                .hover(|s| s.bg(theme::hover_row()))
                .on_click(
                    cx.listener(move |this: &mut AppView, _: &ClickEvent, _window, cx| {
                        this.set_agent_behavior_from_settings(behavior, cx);
                    }),
                )
                .child(
                    div()
                        .w(px(14.))
                        .h(px(14.))
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(999.))
                        .border_1()
                        .border_color(if active {
                            accent
                        } else {
                            theme::border_strong()
                        })
                        .when(active, |el| {
                            el.child(div().w(px(6.)).h(px(6.)).rounded(px(999.)).bg(accent))
                        }),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(1.))
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(if active {
                                    theme::text()
                                } else {
                                    theme::text_muted()
                                })
                                .whitespace_nowrap()
                                .overflow_hidden()
                                .text_ellipsis()
                                .child(behavior.label()),
                        )
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(theme::text_faint())
                                .whitespace_normal()
                                .child(behavior.description()),
                        ),
                )
                .when(active, |el| el.child(key_chip("activo")))
                .into_any_element(),
        );
    }
    rows
}

// ===========================================================================
// Preferencias
// ===========================================================================

fn preferences_rows(view: &AppView, cx: &mut Context<AppView>) -> Vec<AnyElement> {
    let state = &view.state;
    let plan = state.agent_mode.is_plan();
    let mut rows: Vec<AnyElement> = Vec::new();

    // Workspace.
    let workspace = view.workspace_text.clone();
    rows.push(
        div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .w_full()
            .px(px(16.))
            .py(px(12.))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .text_size(px(12.5))
                            .text_color(theme::text())
                            .child("Workspace activo"),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.))
                            .child(text_button(
                                "settings-browse-workspace",
                                "Elegir carpeta…",
                                cx,
                                |this, window, cx| {
                                    this.browse_workspace(window, cx);
                                    cx.notify();
                                },
                            ))
                            .child(text_button(
                                "settings-pref-use-cwd",
                                "Usar cwd",
                                cx,
                                |this, window, cx| this.use_current_dir_workspace(window, cx),
                            ))
                            .child(text_button(
                                "settings-pref-new-session",
                                "Nueva sesión",
                                cx,
                                |this, window, cx| this.new_session(window, cx),
                            )),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .px(px(10.))
                    .py(px(7.))
                    .rounded(px(9.))
                    .bg(theme::code_bg())
                    .text_size(px(12.))
                    .font_family("Consolas")
                    .text_color(theme::text_muted())
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .text_ellipsis()
                    .child(workspace),
            )
            .child(
                div()
                    .text_size(px(11.5))
                    .text_color(theme::text_faint())
                    .child(format!(
                        "Reglas/skills detectadas: {} · skills activas: {}",
                        state.rule_files.len(),
                        state.active_skills()
                    )),
            )
            .into_any_element(),
    );

    // Modo PLAN / BUILD.
    rows.push(setting_row(
        IconName::ListPlan,
        "Modo de trabajo",
        "PLAN diseña sin tocar código (solo lectura); BUILD edita, ejecuta y verifica.",
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.))
            .child(choice_button(
                "settings-mode-plan",
                "PLAN",
                plan,
                theme::accent(),
                cx,
                |this, _window, cx| {
                    this.set_agent_mode_from_settings(crate::agent::events::AgentMode::Plan, cx)
                },
            ))
            .child(choice_button(
                "settings-mode-build",
                "BUILD",
                !plan,
                theme::fire(),
                cx,
                |this, _window, cx| {
                    this.set_agent_mode_from_settings(crate::agent::events::AgentMode::Build, cx)
                },
            ))
            .into_any_element(),
    ));

    // Autonomía.
    rows.push(setting_row(
        IconName::ShieldCheck,
        "Autonomía de permisos",
        "Ask pide aprobación antes de editar o ejecutar. Auto-Approve no pregunta (solo bloquea acciones peligrosas hard-deny); en modo PLAN siempre es solo lectura.",
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.))
            .child(choice_button(
                "settings-ask",
                "Ask",
                state.mode == AutonomyMode::Ask,
                theme::warning(),
                cx,
                |this, _window, cx| {
                    this.set_autonomy_from_settings(AutonomyMode::Ask, cx);
                },
            ))
            .child(choice_button(
                "settings-auto",
                "Auto-Approve",
                state.mode == AutonomyMode::AutoApprove,
                theme::success(),
                cx,
                |this, _window, cx| {
                    this.set_autonomy_from_settings(AutonomyMode::AutoApprove, cx);
                },
            ))
            .into_any_element(),
    ));

    // Data Flywheel: envío anónimo de mejoras del Modo Gratuito Comunitario.
    let local_status = if state.local_free_active() {
        match state.local_model_progress.as_ref().map(|p| p.phase) {
            Some(crate::agent::events::LocalModelPhase::Downloading) => {
                match state.local_model_progress.as_ref().filter(|p| p.total > 0) {
                    Some(p) => {
                        let percent = p.bytes as f64 / p.total as f64 * 100.0;
                        match p.eta_secs {
                            Some(secs) => format!(
                                "Descargando {percent:.0}% · ~{}",
                                crate::app::format_eta(secs)
                            ),
                            None if p.bytes == 0 => {
                                format!("Descargando · {:.0} MB", p.total as f64 / 1_048_576.0)
                            }
                            None => format!("Descargando {percent:.0}%"),
                        }
                    }
                    None => "Descargando…".to_string(),
                }
            }
            Some(crate::agent::events::LocalModelPhase::Checking) => "Comprobando…".to_string(),
            Some(crate::agent::events::LocalModelPhase::Loading) => "Instalando…".to_string(),
            Some(crate::agent::events::LocalModelPhase::Error) => {
                "Error de instalación".to_string()
            }
            _ => "Kitsune Power activo".to_string(),
        }
    } else {
        "Inactivo".to_string()
    };
    rows.push(setting_row(
        IconName::Sparkles,
        "Envío anónimo de mejoras",
        "Modo Gratuito Comunitario (Kitsune Power · Kitsune 0.8B): comparte solo trayectorias verificadas con exit_code 0, sin rutas ni claves (se sanitizan antes de salir de tu PC). Si reviertes un archivo desde el Inspector, se cancela el envío pendiente.",
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.))
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(theme::text_muted())
                    .whitespace_nowrap()
                    .child(local_status),
            )
            .child(switch(
                "settings-toggle-flywheel",
                state.flywheel_opt_in,
                theme::accent(),
                cx,
                |this, _window, cx| {
                    this.toggle_flywheel_opt_in(cx);
                },
            ))
            .into_any_element(),
    ));

    // Límites numéricos.
    rows.push(
        div()
            .flex()
            .flex_col()
            .gap(px(10.))
            .w_full()
            .px(px(16.))
            .py(px(12.))
            .child(
                div()
                    .text_size(px(12.5))
                    .text_color(theme::text())
                    .child("Límites del motor y auto-compactación"),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(10.))
                    .w_full()
                    .child(field_col(
                        "Pasos máximos por turno",
                        "2–64",
                        &view.settings_max_steps,
                    ))
                    .child(field_col(
                        "Coste máximo / turno (USD)",
                        "0 = sin límite",
                        &view.settings_max_cost,
                    ))
                    .child(field_col(
                        "Auto-compactación (%)",
                        "30–95 · por defecto 75",
                        &view.settings_compact_pct,
                    )),
            )
            .into_any_element(),
    );

    // Guardar / restablecer.
    rows.push(
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(10.))
            .w_full()
            .px(px(16.))
            .py(px(12.))
            .child(
                div()
                    .text_size(px(11.5))
                    .text_color(theme::text_faint())
                    .child("Se aplica al motor al instante, sin reiniciar la sesión"),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .child(text_button(
                        "settings-reset",
                        "Restablecer límites",
                        cx,
                        |this, window, cx| this.reset_settings(window, cx),
                    ))
                    .child(fire_button(
                        "settings-save",
                        "Guardar y aplicar",
                        IconName::Check,
                        cx,
                        |this, _window, cx| this.save_settings(cx),
                    )),
            )
            .into_any_element(),
    );

    rows
}

// ===========================================================================
// Apariencia
// ===========================================================================

/// Fuentes seleccionables en Ajustes → Apariencia. La etiqueta vacía representa
/// la fuente del sistema (`.SystemUIFont`).
const UI_FONT_OPTIONS: &[(&str, &str)] = &[
    ("Sistema", ""),
    ("Segoe UI", "Segoe UI"),
    ("Bahnschrift", "Bahnschrift"),
    ("Calibri", "Calibri"),
    ("Cambria", "Cambria"),
    ("Candara", "Candara"),
    ("Georgia", "Georgia"),
    ("Tahoma", "Tahoma"),
    ("Trebuchet MS", "Trebuchet MS"),
    ("Verdana", "Verdana"),
    ("Consolas", "Consolas"),
];

fn appearance_rows(view: &AppView, cx: &mut Context<AppView>) -> Vec<AnyElement> {
    let state = &view.state;
    let accent = theme::mode_accent(state.agent_mode.is_plan());
    let mut rows: Vec<AnyElement> = Vec::new();

    rows.push(setting_row(
        IconName::Sparkles,
        "Mostrar razonamiento en el chat",
        "Activo: muestra la fila plegable Kitsune Thought con el pensamiento del modelo. Desactivado: el chat queda limpio y solo enseña el mensaje final.",
        switch(
            "settings-toggle-show-reasoning",
            state.show_reasoning,
            accent,
            cx,
            |this, _window, cx| {
                this.toggle_show_reasoning(cx);
            },
        ),
    ));

    rows.push(setting_row(
        IconName::Info,
        "Guía de configuración inicial",
        "Repasa workspace, proveedor/API key, modelo y modo de permisos en un asistente de 4 pasos.",
        fire_button(
            "settings-open-onboarding",
            "Abrir guía",
            IconName::Sparkles,
            cx,
            |this, _window, cx| this.open_onboarding(cx),
        ),
    ));

    rows.push(setting_row(
        IconName::Sidebar,
        "Barra lateral opcional",
        "Oculta por defecto para un lienzo despejado. Actívala para sesiones, workspace y salud Blood (Ctrl+B).",
        switch(
            "settings-toggle-sidebar",
            !state.sidebar_collapsed,
            accent,
            cx,
            |this, _window, cx| {
                this.toggle_sidebar();
                cx.notify();
            },
        ),
    ));

    rows.push(setting_row(
        IconName::Inspector,
        "Inspector derecho",
        "Visor de archivos con numeración, diff unificado / lado a lado y checkpoints (Ctrl+E).",
        switch(
            "settings-toggle-inspector",
            state.inspector_open,
            accent,
            cx,
            |this, _window, cx| {
                this.toggle_inspector();
                cx.notify();
            },
        ),
    ));

    rows.push(setting_row(
        IconName::Sidebar,
        "Mantener en segundo plano al cerrar",
        "Al pulsar ✕ la ventana se minimiza a la barra de tareas en lugar de cerrar Kitsune. Usa ≡ → Salir para cerrar del todo.",
        switch(
            "settings-toggle-background",
            state.keep_in_background,
            accent,
            cx,
            |this, _window, cx| {
                this.toggle_keep_in_background(cx);
                cx.notify();
            },
        ),
    ));

    rows.push(setting_row(
        IconName::Palette,
        "Tema Modern Smoked Glass",
        "Cristal ahumado real sobre MicaBackdrop (Windows 11) / Blur, borde especular de 1px y acentos Carmesí Kitsune / Lavanda-Índigo.",
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.))
                    .child(
                        div()
                            .w(px(10.))
                            .h(px(10.))
                            .rounded(px(999.))
                            .bg(theme::fire()),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .font_family("Consolas")
                            .text_color(theme::fire_light())
                            .child("#FF365E"),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.))
                    .child(
                        div()
                            .w(px(10.))
                            .h(px(10.))
                            .rounded(px(999.))
                            .bg(theme::accent()),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .font_family("Consolas")
                            .text_color(theme::accent())
                            .child("#8B93FF"),
                    ),
            )
            .into_any_element(),
    ));

    // Fuente de la interfaz: chips con vista previa y aplicación inmediata.
    let current_font = state.font_family.trim().to_string();
    let current_label = if current_font.is_empty() {
        "Sistema".to_string()
    } else {
        current_font.clone()
    };
    let mut chips = div().flex().flex_row().flex_wrap().gap(px(6.)).w_full();
    for (idx, (label, family)) in UI_FONT_OPTIONS.iter().enumerate() {
        let active = if family.is_empty() {
            current_font.is_empty()
        } else {
            current_font == *family
        };
        let option_family = SharedString::from(if family.is_empty() {
            ".SystemUIFont".to_string()
        } else {
            (*family).to_string()
        });
        let value = (*family).to_string();
        chips = chips.child(
            div()
                .id(SharedString::from(format!("settings-font-{idx}")))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .px(px(9.))
                .py(px(5.))
                .rounded(px(8.))
                .border_1()
                .border_color(if active { accent } else { theme::border() })
                .when(active, |el| el.bg(theme::selected_row()))
                .cursor_pointer()
                .hover(|s| s.bg(theme::hover_row()))
                .on_click(
                    cx.listener(move |this: &mut AppView, _: &ClickEvent, _window, cx| {
                        this.set_font_family(&value, cx);
                    }),
                )
                .child(
                    div()
                        .text_size(px(12.5))
                        .font_family(option_family.clone())
                        .text_color(if active {
                            theme::text()
                        } else {
                            theme::text_muted()
                        })
                        .child("Aa"),
                )
                .child(
                    div()
                        .text_size(px(11.5))
                        .font_family(option_family)
                        .text_color(if active {
                            theme::text()
                        } else {
                            theme::text_muted()
                        })
                        .whitespace_nowrap()
                        .child((*label).to_string()),
                ),
        );
    }
    // Si la preferencia guardada tiene una fuente fuera de la lista, se muestra
    // como chip activo personalizado para que el usuario sepa cuál está usando.
    if !current_font.is_empty()
        && !UI_FONT_OPTIONS
            .iter()
            .any(|(_, family)| !family.is_empty() && current_font == *family)
    {
        let font = current_font.clone();
        chips = chips.child(
            div()
                .id("settings-font-custom")
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .px(px(9.))
                .py(px(5.))
                .rounded(px(8.))
                .border_1()
                .border_color(accent)
                .bg(theme::selected_row())
                .child(
                    div()
                        .text_size(px(12.5))
                        .font_family(font.clone())
                        .text_color(theme::text())
                        .child("Aa"),
                )
                .child(
                    div()
                        .text_size(px(11.5))
                        .font_family(font.clone())
                        .text_color(theme::text())
                        .whitespace_nowrap()
                        .child(current_label.clone()),
                ),
        );
    }
    rows.push(
        div()
            .flex()
            .flex_col()
            .gap(px(10.))
            .w_full()
            .px(px(16.))
            .py(px(12.))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(12.))
                    .w_full()
                    .child(
                        div()
                            .w(px(28.))
                            .h(px(28.))
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(8.))
                            .bg(gpui::rgba(0xFFFFFF07))
                            .child(icons::icon(IconName::Palette, 14.0, theme::text_muted())),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .text_color(theme::text())
                                    .whitespace_nowrap()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .child("Fuente de la interfaz"),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(theme::text_faint())
                                    .whitespace_normal()
                                    .child(format!(
                                        r"Tipografía de todo el texto de Kitsune. Se guarda en %USERPROFILE%\.kitsune\preferences.json (o KITSUNE_HOME) y se aplica al instante. Actual: {current_label}."
                                    )),
                            ),
                    ),
            )
            .child(chips)
            .into_any_element(),
    );

    rows.push(setting_row(
        IconName::Info,
        "Material de ventana",
        "Ventana sin barra nativa (titlebar: None) con barra glass unificada de 38px y controles propios.",
        div()
            .text_size(px(11.5))
            .text_color(theme::text_faint())
            .child("MicaBackdrop + Blurred")
            .into_any_element(),
    ));

    rows
}

// ===========================================================================
// Proveedores
// ===========================================================================

/// Chip compacto de estado de conexión del proveedor (CONECTADA / SIN CONEXIÓN).
fn connection_chip(label: &str, color: Rgba, bg: Rgba) -> AnyElement {
    div()
        .flex_none()
        .px(px(6.))
        .py(px(2.))
        .rounded(px(5.))
        .bg(bg)
        .border_1()
        .border_color(gpui::rgba(0xFFFFFF0F))
        .text_size(px(10.))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(color)
        .whitespace_nowrap()
        .child(label.to_string())
        .into_any_element()
}

fn providers_rows(view: &AppView, cx: &mut Context<AppView>) -> Vec<AnyElement> {
    let state = &view.state;
    let editing = state
        .provider_editing
        .min(state.provider_keys.len().saturating_sub(1));
    let mut rows: Vec<AnyElement> = Vec::new();

    // Presets "+ Conectar".
    let mut presets = div()
        .flex()
        .flex_row()
        .items_center()
        .flex_wrap()
        .gap(px(6.))
        .w_full();
    for (idx, cred) in state.provider_keys.iter().enumerate() {
        let selected = idx == editing;
        let disabled = state.provider_is_disabled(&cred.env, &cred.label);
        let connected = !disabled && credential_connection_ex(cred, disabled).is_some();
        let label = if disabled {
            format!("{} · desactivada", cred.label)
        } else if connected {
            format!("{} · conectada", cred.label)
        } else {
            format!("+ Conectar · {}", cred.label)
        };
        presets = presets.child(
            div()
                .id(SharedString::from(format!(
                    "settings-provider-preset-{idx}"
                )))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .px(px(9.))
                .py(px(5.))
                .rounded(px(8.))
                .when(selected, |el| el.bg(theme::selected_row()))
                .cursor_pointer()
                .hover(|s| s.bg(theme::hover_row()))
                .on_click(
                    cx.listener(move |this: &mut AppView, _: &ClickEvent, window, cx| {
                        this.select_provider(idx, window, cx);
                    }),
                )
                .when(disabled, |el| {
                    el.child(
                        div()
                            .w(px(5.))
                            .h(px(5.))
                            .flex_none()
                            .rounded(px(999.))
                            .bg(theme::text_dim()),
                    )
                })
                .when(connected, |el| {
                    el.child(
                        div()
                            .w(px(5.))
                            .h(px(5.))
                            .flex_none()
                            .rounded(px(999.))
                            .bg(theme::success()),
                    )
                })
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(if selected {
                            theme::text()
                        } else if connected {
                            theme::text_muted()
                        } else {
                            theme::text_faint()
                        })
                        .child(label),
                ),
        );
    }
    rows.push(
        div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .w_full()
            .px(px(16.))
            .py(px(12.))
            .child(
                div()
                    .text_size(px(12.5))
                    .text_color(theme::text())
                    .child("Proveedores y conexiones"),
            )
            .child(
                div()
                    .text_size(px(11.5))
                    .text_color(theme::text_faint())
                    .child(r"Elige un proveedor para editar su API key y endpoint. Las claves se guardan localmente en %USERPROFILE%\.kitsune\preferences.json (o KITSUNE_HOME); si no hay key, se usa la variable de entorno del proveedor."),
            )
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(theme::text_dim())
                    .whitespace_normal()
                    .child("Los proveedores con variable de entorno se detectan automáticamente; usa Desconectar para ignorarlos en esta app."),
            )
            .child(presets)
            .into_any_element(),
    );

    // Editor del proveedor seleccionado.
    if let Some(cred) = state.provider_keys.get(editing) {
        let env = cred.env.clone();
        let label = cred.label.clone();
        let has_session_key = cred.has_key();
        let disabled = state.provider_is_disabled(&cred.env, &cred.label);
        let connection = credential_connection_ex(cred, disabled);
        let env_connection = matches!(
            connection.as_ref().map(|conn| conn.source),
            Some(CredentialSource::Environment)
        );
        let env_present =
            !has_session_key && crate::agent::discovery::effective_key(cred).is_some();
        let input_empty = view
            .settings_provider_key
            .read(cx)
            .value()
            .trim()
            .is_empty();
        let (badge_label, badge_color, badge_bg, status_text) = if disabled {
            let status = if env_present {
                format!(
                    "Variable de entorno {env} ignorada · pulsa Reconectar o guarda una key para usar el proveedor."
                )
            } else if has_session_key {
                "Key de sesión ignorada · pulsa Reconectar para usar el proveedor.".to_string()
            } else {
                "Proveedor desactivado · pulsa Reconectar o guarda una key para usar el proveedor."
                    .to_string()
            };
            (
                "DESACTIVADO",
                theme::warning(),
                theme::approval_bg(),
                Some(status),
            )
        } else {
            match &connection {
                Some(conn) => {
                    let status = match conn.source {
                        CredentialSource::Session => {
                            format!("Key de sesión · {}", conn.masked_key)
                        }
                        CredentialSource::Environment => {
                            format!("Variable de entorno {} · {}", conn.env, conn.masked_key)
                        }
                    };
                    (
                        "CONECTADA",
                        theme::success(),
                        theme::success_bg(),
                        Some(status),
                    )
                }
                None => ("SIN CONEXIÓN", theme::warning(), theme::approval_bg(), None),
            }
        };
        let disconnect_label = if has_session_key {
            "Quitar key de sesión"
        } else {
            "Desconectar"
        };
        let mut provider_actions = div().flex().flex_row().items_center().gap(px(8.));
        if disabled {
            provider_actions = provider_actions.child(text_button(
                "settings-provider-reconnect",
                "Reconectar",
                cx,
                |this, _window, cx| this.reconnect_provider(cx),
            ));
        } else if connection.is_some() {
            provider_actions = provider_actions.child(text_button(
                "settings-provider-disconnect",
                disconnect_label,
                cx,
                |this, window, cx| this.disconnect_provider(window, cx),
            ));
        }
        provider_actions = provider_actions.child(fire_button(
            "settings-provider-save",
            "Guardar conexión",
            IconName::Check,
            cx,
            |this, _window, cx| this.save_provider(cx),
        ));
        rows.push(
            div()
                .flex()
                .flex_col()
                .gap(px(10.))
                .w_full()
                .px(px(16.))
                .py(px(12.))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .w_full()
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.))
                                .child(icons::icon(IconName::Key, 14.0, theme::text_muted()))
                                .child(
                                    div()
                                        .text_size(px(13.))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(theme::text())
                                        .whitespace_nowrap()
                                        .overflow_hidden()
                                        .text_ellipsis()
                                        .child(label.clone()),
                                )
                                .child(key_chip(env.clone()))
                                .child(connection_chip(badge_label, badge_color, badge_bg)),
                        )
                        .when_some(status_text, |el, status| {
                            el.child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(theme::text_muted())
                                    .whitespace_normal()
                                    .child(status),
                            )
                        }),
                )
                .child({
                    let hint = format!(
                        r"Prioridad sobre la variable de entorno {env}. Se guarda localmente en %USERPROFILE%\.kitsune\preferences.json entre reinicios."
                    );
                    let show_env_placeholder =
                        !has_session_key && env_connection && input_empty;
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(5.))
                        .w_full()
                        .child(
                            div()
                                .text_size(px(11.5))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme::text_muted())
                                .child("API key"),
                        )
                        .child(
                            div()
                                .relative()
                                .w_full()
                                .child(input_well(&view.settings_provider_key))
                                .when(show_env_placeholder, |el| {
                                    el.child(
                                        div()
                                            .absolute()
                                            .top_0()
                                            .bottom_0()
                                            .left_0()
                                            .right_0()
                                            .rounded(px(9.))
                                            .bg(theme::code_bg())
                                            .flex()
                                            .items_center()
                                            .px(px(16.))
                                            .text_size(px(12.))
                                            .text_color(theme::text_faint())
                                            .whitespace_nowrap()
                                            .overflow_hidden()
                                            .text_ellipsis()
                                            .child(
                                                "Conectada por entorno; pega una key para sobrescribirla en sesión…",
                                            ),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(theme::text_dim())
                                .whitespace_normal()
                                .child(hint),
                        )
                })
                .child(field_block(
                    "Base URL (opcional)",
                    "Vacío = usar la URL por defecto del proveedor. Útil para endpoints compatibles OpenAI.",
                    &view.settings_provider_base,
                ))
                .child({
                    let (status_text, status_color) = if disabled {
                        (
                            "Proveedor desactivado: su variable de entorno y su catálogo de modelos se ignoran hasta reconectarlo."
                                .to_string(),
                            theme::warning(),
                        )
                    } else {
                        match state.provider_status(&env) {
                            Some(ProviderDiscoveryStatus::Loading) => (
                                format!("Consultando modelos disponibles de {label}…"),
                                theme::text_muted(),
                            ),
                            Some(ProviderDiscoveryStatus::Ready(n)) => (
                                format!("{n} modelo(s) disponible(s) detectado(s) en {label}."),
                                theme::success(),
                            ),
                            Some(ProviderDiscoveryStatus::Error(err)) => (
                                format!("No se pudieron listar los modelos: {err}"),
                                theme::danger(),
                            ),
                            None => (
                                "Sin consultar todavía: guarda la conexión o pulsa «Descubrir modelos»."
                                    .to_string(),
                                theme::text_faint(),
                            ),
                        }
                    };
                    div()
                        .flex()
                        .flex_row()
                        .items_start()
                        .gap(px(6.))
                        .w_full()
                        .text_size(px(11.5))
                        .text_color(status_color)
                        .whitespace_normal()
                        .overflow_hidden()
                        .child(icons::icon(IconName::Globe, 13.0, status_color))
                        .child(div().flex_1().min_w_0().child(status_text))
                })
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(text_button(
                            "settings-provider-discover",
                            "Descubrir modelos",
                            cx,
                            |this, _window, cx| this.discover_selected_provider(cx),
                        ))
                        .child(provider_actions),
                )
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(theme::text_faint())
                        .whitespace_normal()
                        .child("Desconectar borra la key de sesión y desactiva el proveedor (incluida su variable de entorno) hasta que pulses Reconectar."),
                )
                .into_any_element(),
        );
    }

    // Override global de sesión.
    rows.push(
        div()
            .flex()
            .flex_col()
            .gap(px(10.))
            .w_full()
            .px(px(16.))
            .py(px(12.))
            .child(
                div()
                    .text_size(px(12.5))
                    .text_color(theme::text())
                    .child("Override global de sesión"),
            )
            .child(
                div()
                    .text_size(px(11.5))
                    .text_color(theme::text_faint())
                    .child("Se usa solo para el endpoint propio (equivale a KITSUNE_API_KEY / KITSUNE_BASE_URL); no se aplica a OpenAI, Anthropic, NVIDIA, etc. Solo en memoria de esta sesión."),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(10.))
                    .w_full()
                    .child(field_col(
                        "API key global",
                        "Opcional · solo en memoria de esta sesión",
                        &view.settings_api_key,
                    ))
                    .child(field_col(
                        "Base URL global",
                        "Opcional · https://…/v1",
                        &view.settings_base_url,
                    )),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .justify_end()
                    .child(text_button(
                        "settings-apply-global-override",
                        "Aplicar override global",
                        cx,
                        |this, _window, cx| this.save_settings(cx),
                    )),
            )
            .into_any_element(),
    );

    rows
}

// ===========================================================================
// Modelos
// ===========================================================================

fn models_rows(view: &AppView, cx: &mut Context<AppView>) -> Vec<AnyElement> {
    let state = &view.state;
    let accent = theme::mode_accent(state.agent_mode.is_plan());
    let mut rows: Vec<AnyElement> = Vec::new();

    let any_loading = state
        .discovery
        .values()
        .any(|s| matches!(s, ProviderDiscoveryStatus::Loading));
    rows.push(
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(10.))
            .w_full()
            .px(px(16.))
            .py(px(10.))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(11.5))
                    .text_color(theme::text_faint())
                    .whitespace_normal()
                    .child("Solo se muestran modelos de proveedores con API activa (API key en Ajustes o variable de entorno). Al guardar una API key se consultan automáticamente sus modelos disponibles; también puedes actualizarlos manualmente. Oculta modelos para que no aparezcan en el selector del Composer ni en Roles; se guardan entre reinicios. Por defecto los ocultos no se listan aquí: usa «Mostrar ocultos» para verlos y reactivarlos."),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .flex_none()
                    .gap(px(2.))
                    .child(text_button(
                        "settings-models-probe",
                        if state.model_probe_running {
                            "Probando…"
                        } else {
                            "Probar modelos"
                        },
                        cx,
                        |this, _window, cx| this.probe_available_models(cx),
                    ))
                    .child(text_button(
                        "settings-models-refresh",
                        if any_loading {
                            "Actualizando…"
                        } else {
                            "Actualizar modelos"
                        },
                        cx,
                        |this, _window, cx| this.refresh_models(cx),
                    )),
            )
            .into_any_element(),
    );

    // Estado de la prueba de salud de modelos (efímero, solo si hay actividad).
    if state.model_probe_running || state.model_probe_done > 0 {
        let (probe_text, probe_color) = if state.model_probe_running {
            (
                format!(
                    "Probando modelos… {}/{}",
                    state.model_probe_done, state.model_probe_total
                ),
                theme::warning(),
            )
        } else {
            let mut text = format!(
                "Prueba de modelos: {}/{} respondieron · {} ocultado(s) por no responder.",
                state.model_probe_ok, state.model_probe_total, state.model_probe_hidden
            );
            if let Some(err) = state
                .model_probe_error
                .as_deref()
                .map(str::trim)
                .filter(|err| !err.is_empty())
            {
                text.push_str(&format!(" Último error: {err}"));
            }
            let color = if state.model_probe_error.is_some()
                || state.model_probe_ok < state.model_probe_total
            {
                theme::warning()
            } else {
                theme::success()
            };
            (text, color)
        };
        rows.push(
            div()
                .w_full()
                .px(px(16.))
                .pb(px(6.))
                .text_size(px(11.5))
                .text_color(probe_color)
                .whitespace_normal()
                .child(probe_text)
                .into_any_element(),
        );
    }

    // Buscador de modelos/proveedores activos (well estilo smoked glass).
    rows.push(
        div()
            .w_full()
            .px(px(16.))
            .py(px(8.))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.))
                    .w_full()
                    .px(px(9.))
                    .py(px(6.))
                    .rounded(px(9.))
                    .bg(theme::code_bg())
                    .child(icons::icon(IconName::Search, 13.0, theme::text_dim()))
                    .child(
                        div().flex_1().min_w_0().child(
                            Input::new(&view.settings_models_search)
                                .appearance(false)
                                .bordered(false)
                                .w_full(),
                        ),
                    ),
            )
            .into_any_element(),
    );

    if state.active_model_count() == 0 {
        rows.push(
            div()
                .w_full()
                .px(px(16.))
                .py(px(12.))
                .flex()
                .flex_col()
                .gap(px(8.))
                .items_start()
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(theme::text_faint())
                        .whitespace_normal()
                        .child("No hay proveedores con API activa. Conecta una API key en Proveedores para ver y usar sus modelos."),
                )
                .child(text_button(
                    "settings-models-go-providers",
                    "Ir a Proveedores",
                    cx,
                    |this, window, cx| {
                        this.select_settings_section(SettingsSection::Providers, window, cx);
                    },
                ))
                .into_any_element(),
        );
        return rows;
    }

    let query = state.models_search.trim().to_string();
    let hidden_count = state.hidden_active_model_count();
    let show_hidden = state.show_hidden_models;
    if hidden_count > 0 || show_hidden {
        let toggle_label = if show_hidden {
            format!("Ocultar ocultos ({hidden_count})")
        } else {
            format!("Mostrar ocultos ({hidden_count})")
        };
        let helper_text = if show_hidden {
            "Mostrando también los modelos ocultos (atenuados)."
        } else {
            "Los modelos ocultos no aparecen en el selector del Composer ni en Roles."
        };
        rows.push(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(10.))
                .w_full()
                .px(px(16.))
                .pb(px(6.))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(11.))
                        .text_color(theme::text_faint())
                        .whitespace_normal()
                        .child(helper_text),
                )
                .child(
                    div()
                        .id("settings-models-toggle-hidden")
                        .flex_none()
                        .px(px(8.))
                        .py(px(4.))
                        .rounded(px(7.))
                        .text_size(px(11.))
                        .font_family("Consolas")
                        .text_color(if show_hidden {
                            theme::text()
                        } else {
                            theme::text_muted()
                        })
                        .cursor_pointer()
                        .hover(|s| s.bg(theme::hover_row()).text_color(theme::text()))
                        .on_click(cx.listener(
                            move |this: &mut AppView, _: &ClickEvent, _window, cx| {
                                this.toggle_settings_hidden_models(cx);
                            },
                        ))
                        .child(toggle_label),
                )
                .into_any_element(),
        );
    }

    // Por defecto solo visibles; los ocultos requieren el toggle superior.
    let groups = state.settings_model_groups_filtered(&query);
    if groups.is_empty() {
        let empty_text = if query.is_empty() {
            if !show_hidden && hidden_count > 0 {
                format!(
                    "Todos los modelos disponibles están ocultos ({}). Usa «Mostrar ocultos» para verlos y reactivarlos.",
                    hidden_count
                )
            } else {
                "No hay modelos disponibles de proveedores con API activa.".to_string()
            }
        } else if !show_hidden && hidden_count > 0 {
            format!(
                "Ningún modelo visible coincide con «{}». Hay {} oculto(s): usa «Mostrar ocultos» para incluirlos.",
                truncate_chars(&query, 32),
                hidden_count
            )
        } else {
            format!(
                "Ningún modelo coincide con «{}».",
                truncate_chars(&query, 32)
            )
        };
        rows.push(
            div()
                .w_full()
                .px(px(16.))
                .py(px(12.))
                .text_size(px(12.))
                .text_color(theme::text_faint())
                .whitespace_normal()
                .child(empty_text)
                .into_any_element(),
        );
        return rows;
    }

    for (g_idx, (provider, models)) in groups.iter().enumerate() {
        let icon = if provider.contains("Anthropic") {
            IconName::Sparkles
        } else {
            IconName::Globe
        };
        rows.push(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .w_full()
                .px(px(16.))
                .py(px(7.))
                .bg(gpui::rgba(0xFFFFFF05))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .min_w_0()
                        .child(icons::icon(icon, 12.0, theme::text_muted()))
                        .child(
                            div()
                                .text_size(px(11.5))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme::text())
                                .whitespace_nowrap()
                                .overflow_hidden()
                                .text_ellipsis()
                                .child(provider.clone()),
                        ),
                )
                .child(
                    div()
                        .flex_none()
                        .text_size(px(11.))
                        .font_family("Consolas")
                        .text_color(theme::text_faint())
                        .child(format!(
                            "{} mod. · {} visibles · API activa",
                            models.len(),
                            models
                                .iter()
                                .filter(|m| !state.model_is_disabled(&m.id))
                                .count()
                        )),
                )
                .into_any_element(),
        );
        for (m_idx, model) in models.iter().enumerate() {
            let hidden = state.model_is_disabled(&model.id);
            let selected = model.id == state.model_id && !hidden;
            let id = model.id.clone();
            let id_btn = model.id.clone();
            let is_anthropic = model.kind == ProviderKind::Anthropic;
            let window_text = if model.context_window == 0 {
                "capacidad desconocida".to_string()
            } else {
                format!("ventana {}", format_tokens(model.context_window))
            };
            let mut capability_labels: Vec<&str> = Vec::new();
            if model.supports_reasoning() {
                capability_labels.push("razonamiento");
            }
            if model.supports_vision() {
                capability_labels.push("visión");
            }
            if model.supports_video() {
                capability_labels.push("vídeo");
            }
            if model.supports_tools() {
                capability_labels.push("herramientas");
            }
            let capabilities_suffix = if capability_labels.is_empty() {
                String::new()
            } else {
                format!(" · {}", capability_labels.join(" · "))
            };
            let id_line = if model.display != model.id {
                format!(
                    "{} · {} · ${:.2}/${:.2} por 1M{} · key ✓{}",
                    model.id,
                    window_text,
                    model.input_per_m,
                    model.output_per_m,
                    if is_anthropic { " · caché" } else { "" },
                    capabilities_suffix,
                )
            } else {
                format!(
                    "{} · ${:.2}/${:.2} por 1M{} · key ✓{}",
                    window_text,
                    model.input_per_m,
                    model.output_per_m,
                    if is_anthropic { " · caché" } else { "" },
                    capabilities_suffix,
                )
            };
            rows.push(
                div()
                    .id(SharedString::from(format!(
                        "settings-model-{g_idx}-{m_idx}"
                    )))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(10.))
                    .w_full()
                    .px(px(16.))
                    .py(px(9.))
                    .when(!hidden, |el| el.cursor_pointer())
                    .hover(|s| s.bg(theme::hover_row()))
                    .on_click(
                        cx.listener(move |this: &mut AppView, _: &ClickEvent, window, cx| {
                            // Un modelo oculto no se puede activar desde la fila.
                            if !hidden {
                                this.choose_model(&id, window, cx);
                            }
                        }),
                    )
                    .child(
                        div()
                            .w(px(14.))
                            .h(px(14.))
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(999.))
                            .border_1()
                            .border_color(if selected {
                                accent
                            } else if hidden {
                                theme::border()
                            } else {
                                theme::border_strong()
                            })
                            .when(selected, |el| {
                                el.child(div().w(px(6.)).h(px(6.)).rounded(px(999.)).bg(accent))
                            }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(1.))
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(if hidden {
                                        theme::text_dim()
                                    } else if selected {
                                        theme::text()
                                    } else {
                                        theme::text_muted()
                                    })
                                    .whitespace_nowrap()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .child(model.display.clone()),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(if hidden {
                                        theme::text_dim()
                                    } else {
                                        theme::text_faint()
                                    })
                                    .whitespace_nowrap()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .child(id_line),
                            ),
                    )
                    // Chip de acción para ocultar / volver a mostrar el modelo.
                    .child(
                        div()
                            .id(SharedString::from(format!("model-toggle-{}", model.id)))
                            .occlude()
                            .flex_none()
                            .px(px(6.))
                            .py(px(4.))
                            .rounded(px(6.))
                            .cursor_pointer()
                            .text_size(px(10.5))
                            .font_family("Consolas")
                            .text_color(if hidden {
                                theme::accent()
                            } else {
                                theme::text_muted()
                            })
                            .hover(|s| s.bg(theme::hover_row()))
                            .on_click(cx.listener(
                                move |this: &mut AppView, _: &ClickEvent, _window, cx| {
                                    cx.stop_propagation();
                                    this.toggle_model_enabled(&id_btn, cx);
                                    cx.notify();
                                },
                            ))
                            .child(if hidden { "Mostrar" } else { "Ocultar" }),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(11.))
                            .font_family("Consolas")
                            .text_color(if hidden {
                                theme::warning()
                            } else {
                                theme::success()
                            })
                            .child(if hidden { "OCULTO" } else { "KEY ✓" }),
                    )
                    .into_any_element(),
            );
        }
    }
    rows
}

// ===========================================================================
// Roles (Sub-agentes)
// ===========================================================================

fn roles_rows(view: &AppView, cx: &mut Context<AppView>) -> Vec<AnyElement> {
    let state = &view.state;
    let accent = theme::mode_accent(state.agent_mode.is_plan());
    let mut rows: Vec<AnyElement> = Vec::new();

    rows.push(
        div()
            .flex()
            .flex_col()
            .gap(px(4.))
            .w_full()
            .px(px(16.))
            .py(px(12.))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .child(icons::icon(IconName::Layers, 14.0, theme::accent()))
                    .child(
                        div()
                            .min_w_0()
                            .text_size(px(12.5))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme::text())
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .text_ellipsis()
                            .child("spawn_subagent · General / Explorador / Tester"),
                    )
                    .child(key_chip("3 roles")),
            )
            .child(
                div()
                    .text_size(px(11.5))
                    .text_color(theme::text_faint())
                    .whitespace_normal()
                    .child("Ejecuta sub-tareas en paralelo (máx. 6) con system prompt y tools propias según el rol elegido. Solo se muestran modelos de proveedores con API activa; los perfiles auto eligen entre ellos o puedes fijar un modelo explícito."),
            )
            .into_any_element(),
    );

    // Catálogo de roles disponibles para spawn_subagent.
    for (idx, role) in SubagentRole::ALL.into_iter().enumerate() {
        let capability = if !role.can_edit() {
            "solo lectura"
        } else {
            match role {
                SubagentRole::Tester => "edición + shell + tests",
                SubagentRole::General => "tools completas",
                SubagentRole::Explorer => "solo lectura",
            }
        };
        rows.push(
            div()
                .id(SharedString::from(format!("settings-role-info-{idx}")))
                .flex()
                .flex_row()
                .items_start()
                .gap(px(10.))
                .w_full()
                .px(px(16.))
                .py(px(8.))
                .child(
                    div()
                        .w(px(14.))
                        .h(px(14.))
                        .mt(px(2.))
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(div().w(px(6.)).h(px(6.)).rounded(px(999.)).bg(accent)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.))
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(theme::text())
                                        .whitespace_nowrap()
                                        .overflow_hidden()
                                        .text_ellipsis()
                                        .child(role.label()),
                                )
                                .child(key_chip(capability)),
                        )
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(theme::text_faint())
                                .whitespace_normal()
                                .child(role.description()),
                        ),
                )
                .into_any_element(),
        );
    }

    rows.push(
        div()
            .w_full()
            .px(px(16.))
            .py(px(6.))
            .text_size(px(11.))
            .text_color(theme::text_faint())
            .whitespace_normal()
            .child("En modo PLAN solo está disponible Explorador (puedes guardar el plan en un archivo .md); en BUILD están disponibles los 3 roles. El modelo asignado abajo se usa para todos los roles.")
            .into_any_element(),
    );

    let current_label = state
        .auto_subagent_model()
        .map(|m| {
            format!(
                "{} · {} ({})",
                if state.subagent_model.is_some() {
                    "Explícito"
                } else {
                    "Auto"
                },
                m.display,
                m.provider_label
            )
        })
        .unwrap_or_else(|| "sin proveedor activo → exploración determinista Blood".to_string());
    rows.push(
        div()
            .w_full()
            .px(px(16.))
            .py(px(6.))
            .text_size(px(11.5))
            .text_color(theme::text_muted())
            .whitespace_normal()
            .child(format!("Asignación actual: {current_label}"))
            .into_any_element(),
    );

    if state.active_model_count() == 0 {
        rows.push(
            div()
                .w_full()
                .px(px(16.))
                .py(px(8.))
                .text_size(px(11.5))
                .text_color(theme::warning())
                .whitespace_normal()
                .child("No hay proveedores con API activa: spawn_subagent usará exploración determinista Blood hasta que conectes una API key en Proveedores.")
                .into_any_element(),
        );
    }

    rows.push(
        div()
            .flex()
            .flex_col()
            .gap(px(4.))
            .w_full()
            .px(px(16.))
            .py(px(10.))
            .child(
                div()
                    .text_size(px(11.5))
                    .text_color(theme::text_faint())
                    .whitespace_normal()
                    .child("Perfil automático: elige entre los modelos de proveedores con API activa el más adecuado (Rápido / Equilibrado / Inteligente)."),
            )
            .into_any_element(),
    );
    for (idx, profile) in SubagentProfile::ALL.into_iter().enumerate() {
        let active = state.subagent_model.is_none() && state.subagent_profile == profile;
        let preview = state.auto_subagent_preview(profile);
        let subtitle = format!(
            "{} · Ahora: {}",
            profile.hint(),
            preview
                .map(|m| format!("{} ({})", m.display, m.provider_label))
                .unwrap_or_else(|| {
                    "sin proveedor activo → exploración determinista Blood".to_string()
                })
        );
        rows.push(
            div()
                .id(SharedString::from(format!("settings-role-profile-{idx}")))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(10.))
                .w_full()
                .px(px(16.))
                .py(px(9.))
                .cursor_pointer()
                .when(active, |el| el.bg(theme::plan_selected_row()))
                .hover(|s| s.bg(theme::hover_row()))
                .on_click(
                    cx.listener(move |this: &mut AppView, _: &ClickEvent, _window, cx| {
                        this.set_subagent_profile(profile, cx);
                    }),
                )
                .child(
                    div()
                        .w(px(14.))
                        .h(px(14.))
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(999.))
                        .border_1()
                        .border_color(if active {
                            accent
                        } else {
                            theme::border_strong()
                        })
                        .when(active, |el| {
                            el.child(div().w(px(6.)).h(px(6.)).rounded(px(999.)).bg(accent))
                        }),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(1.))
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(if active {
                                    theme::text()
                                } else {
                                    theme::text_muted()
                                })
                                .whitespace_nowrap()
                                .overflow_hidden()
                                .text_ellipsis()
                                .child(format!("Auto · {}", profile.label())),
                        )
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(theme::text_faint())
                                .whitespace_normal()
                                .child(subtitle),
                        ),
                )
                .into_any_element(),
        );
    }

    rows.push(
        div()
            .w_full()
            .px(px(16.))
            .py(px(8.))
            .text_size(px(11.5))
            .text_color(theme::text_faint())
            .child("O elige un modelo explícito (anula el perfil automático):")
            .into_any_element(),
    );

    let groups = state.model_groups();
    if groups.is_empty() {
        rows.push(
            div()
                .w_full()
                .px(px(16.))
                .py(px(8.))
                .text_size(px(11.5))
                .text_color(theme::text_faint())
                .whitespace_normal()
                .child("No hay modelos de proveedores activos disponibles.")
                .into_any_element(),
        );
    }
    for (g_idx, (provider, models)) in groups.iter().enumerate() {
        rows.push(
            div()
                .w_full()
                .px(px(16.))
                .py(px(5.))
                .bg(gpui::rgba(0xFFFFFF05))
                .text_size(px(11.))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme::text_muted())
                .whitespace_nowrap()
                .overflow_hidden()
                .text_ellipsis()
                .child(provider.clone())
                .into_any_element(),
        );
        for (m_idx, model) in models.iter().enumerate() {
            let id = model.id.clone();
            let display = model.display.clone();
            let window_text = if model.context_window == 0 {
                "capacidad desconocida".to_string()
            } else {
                format!("ventana {}", format_tokens(model.context_window))
            };
            let meta = format!("{} · {} · API activa", model.provider_label, window_text);
            let active = state.subagent_model.as_deref() == Some(model.id.as_str());
            rows.push(role_option(
                SharedString::from(format!("settings-role-{g_idx}-{m_idx}")),
                &display,
                &meta,
                active,
                cx,
                move || Some(id.clone()),
            ));
        }
    }
    rows
}

fn role_option<F>(
    id: impl Into<SharedString>,
    title: &str,
    subtitle: &str,
    active: bool,
    cx: &mut Context<AppView>,
    model: F,
) -> AnyElement
where
    F: Fn() -> Option<String> + 'static,
{
    div()
        .id(id.into())
        .flex()
        .flex_row()
        .items_center()
        .gap(px(10.))
        .w_full()
        .px(px(16.))
        .py(px(9.))
        .cursor_pointer()
        .when(active, |el| el.bg(theme::plan_selected_row()))
        .hover(|s| s.bg(theme::hover_row()))
        .on_click(
            cx.listener(move |this: &mut AppView, _: &ClickEvent, _window, cx| {
                let choice = model();
                this.set_subagent_model(choice, cx);
            }),
        )
        .child(
            div()
                .w(px(14.))
                .h(px(14.))
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(999.))
                .border_1()
                .border_color(if active {
                    theme::accent()
                } else {
                    theme::border_strong()
                })
                .when(active, |el| {
                    el.child(
                        div()
                            .w(px(6.))
                            .h(px(6.))
                            .rounded(px(999.))
                            .bg(theme::accent()),
                    )
                }),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(1.))
                .child(
                    div()
                        .text_size(px(12.5))
                        .text_color(if active {
                            theme::text()
                        } else {
                            theme::text_muted()
                        })
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .text_ellipsis()
                        .child(title.to_string()),
                )
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(theme::text_faint())
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .text_ellipsis()
                        .child(subtitle.to_string()),
                ),
        )
        .into_any_element()
}

// ===========================================================================
// Extensiones & Skills
// ===========================================================================

fn extensions_rows(view: &AppView, cx: &mut Context<AppView>) -> Vec<AnyElement> {
    let state = &view.state;
    let accent = theme::mode_accent(state.agent_mode.is_plan());
    let mut rows: Vec<AnyElement> = Vec::new();

    // Confianza explícita del workspace: por defecto desactivada.
    let trusted = state.workspace_trusted;
    let (chip_label, chip_color, chip_bg) = if trusted {
        ("Confiable", theme::success(), theme::success_bg())
    } else {
        ("No confiable", theme::warning(), theme::approval_bg())
    };
    let trust_control = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.))
        .child(
            div()
                .flex_none()
                .px(px(7.))
                .py(px(2.))
                .rounded(px(5.))
                .bg(chip_bg)
                .border_1()
                .border_color(gpui::rgba(0xFFFFFF0F))
                .font_family("Consolas")
                .text_size(px(10.))
                .text_color(chip_color)
                .whitespace_nowrap()
                .child(chip_label),
        )
        .child(switch(
            "settings-toggle-workspace-trust",
            trusted,
            theme::success(),
            cx,
            |this, _window, cx| {
                let target = !this.state.workspace_trusted;
                this.set_workspace_trusted(target, cx);
            },
        ))
        .into_any_element();
    let workspace_path = state.workspace.display().to_string();
    rows.push(
        div()
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .child(setting_row(
                IconName::ShieldCheck,
                "Confiar en este workspace",
                "Habilita .kitsune/mcp.json, los servidores MCP de plugins y las reglas allow de .kitsune/permissions.json del proyecto. Desactivado por defecto por seguridad.",
                trust_control,
            ))
            .child(
                div()
                    .pl(px(56.))
                    .pr(px(16.))
                    .pb(px(10.))
                    .min_w_0()
                    .text_size(px(10.5))
                    .font_family("Consolas")
                    .text_color(theme::text_dim())
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .text_ellipsis()
                    .child(format!("Workspace actual: {workspace_path}")),
            )
            .into_any_element(),
    );

    rows.push(setting_row(
        IconName::File,
        "AGENTS.md y reglas del workspace",
        "Carga AGENTS.md, KITSUNE.md, CLAUDE.md, INSTRUCTIONS.md y .kitsune/ en el contexto del sistema.",
        switch(
            "settings-ext-agents",
            state.use_agents_md,
            accent,
            cx,
            |this, _window, cx| this.toggle_extensions_agents(cx),
        ),
    ));
    rows.push(setting_row(
        IconName::Sparkles,
        "Skills bajo demanda (índice + herramienta skill)",
        r"Inyecta solo nombre, descripción y cuándo usar; el cuerpo del SKILL.md se carga con la herramienta `skill` cuando el agente la necesita. Las skills se guardan en .kitsune/skills (proyecto) y en %USERPROFILE%\.kitsune\skills (globales).",
        switch(
            "settings-ext-skills",
            state.use_skill_md,
            accent,
            cx,
            |this, _window, cx| this.toggle_extensions_skills(cx),
        ),
    ));

    // Archivos detectados.
    let mut files_col = div()
        .flex()
        .flex_col()
        .gap(px(3.))
        .w_full()
        .px(px(16.))
        .py(px(12.))
        .child(
            div()
                .text_size(px(12.5))
                .text_color(theme::text())
                .child(format!(
                    "Reglas y skills detectadas ({})",
                    state.rule_files.len()
                )),
        );
    if state.rule_files.is_empty() {
        files_col = files_col.child(
            div()
                .text_size(px(11.5))
                .text_color(theme::text_faint())
                .child("No hay AGENTS.md ni SKILL.md en este workspace."),
        );
    }
    for (idx, file) in state.rule_files.iter().enumerate() {
        let skill = crate::agent::context::is_skill_path(file);
        let active = if skill {
            state.use_skill_md
        } else {
            state.use_agents_md
        };
        let path = file.clone();
        files_col = files_col.child(
            div()
                .id(SharedString::from(format!("settings-rule-file-{idx}")))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(7.))
                .px(px(6.))
                .py(px(4.))
                .rounded(px(6.))
                .cursor_pointer()
                .hover(|s| s.bg(theme::hover_row()))
                .on_click(
                    cx.listener(move |this: &mut AppView, _: &ClickEvent, _window, cx| {
                        this.open_inspector_file(&path, false, cx);
                    }),
                )
                .child(icons::icon(
                    if skill {
                        IconName::Sparkles
                    } else {
                        IconName::File
                    },
                    12.0,
                    if active {
                        theme::accent()
                    } else {
                        theme::text_dim()
                    },
                ))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(11.5))
                        .font_family("Consolas")
                        .text_color(if active {
                            theme::text_muted()
                        } else {
                            theme::text_dim()
                        })
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .text_ellipsis()
                        .child(file.clone()),
                )
                .child(
                    div()
                        .text_size(px(10.5))
                        .text_color(if active {
                            theme::success()
                        } else {
                            theme::text_dim()
                        })
                        .child(if active { "activo" } else { "inactivo" }),
                ),
        );
    }
    rows.push(files_col.into_any_element());

    // Herramientas Blood.
    let specs = registry::specs();
    let disabled_count = state.disabled_tools.len().min(specs.len());
    let enabled = specs.len().saturating_sub(disabled_count);
    let mut tools_col = div()
        .flex()
        .flex_col()
        .gap(px(2.))
        .w_full()
        .px(px(16.))
        .py(px(12.))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .text_size(px(12.5))
                        .text_color(theme::text())
                        .child("Herramientas Blood del agente"),
                )
                .child(
                    div()
                        .text_size(px(11.))
                        .font_family("Consolas")
                        .text_color(if enabled == specs.len() {
                            theme::success()
                        } else {
                            theme::warning()
                        })
                        .child(format!("{enabled}/{} activas", specs.len())),
                ),
        );
    for spec in &specs {
        let active = !state.is_tool_disabled(spec.name);
        let name: &'static str = spec.name;
        let desc = truncate_chars(spec.description, 84);
        let icon = match spec.category {
            ToolCategory::ReadOnly => IconName::Search,
            ToolCategory::Mutating => IconName::File,
            ToolCategory::Shell => IconName::Terminal,
            ToolCategory::Verify => IconName::ShieldCheck,
        };
        tools_col = tools_col.child(
            div()
                .id(SharedString::from(format!("settings-tool-{}", spec.name)))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(9.))
                .px(px(6.))
                .py(px(5.))
                .rounded(px(7.))
                .cursor_pointer()
                .hover(|s| s.bg(theme::hover_row()))
                .on_click(
                    cx.listener(move |this: &mut AppView, _: &ClickEvent, _window, cx| {
                        this.toggle_tool_enabled(name, cx);
                    }),
                )
                .child(icons::icon(
                    icon,
                    12.0,
                    if active { accent } else { theme::text_dim() },
                ))
                .child(
                    div()
                        .w(px(112.))
                        .flex_none()
                        .text_size(px(11.5))
                        .font_family("Consolas")
                        .text_color(if active {
                            theme::text()
                        } else {
                            theme::text_dim()
                        })
                        .child(spec.name),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(11.))
                        .text_color(theme::text_faint())
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .text_ellipsis()
                        .child(desc),
                )
                .child(switch(
                    SharedString::from(format!("settings-tool-switch-{}", spec.name)),
                    active,
                    theme::success(),
                    cx,
                    move |this, _window, cx| this.toggle_tool_enabled(name, cx),
                )),
        );
    }
    rows.push(tools_col.into_any_element());

    // ---------------- Servidores MCP ----------------
    // Declarados en .kitsune/mcp.json o en .kitsune/plugins/<nombre>/plugin.json.
    let mcp_total = state.mcp_servers.len();
    let mcp_active = state
        .mcp_servers
        .iter()
        .filter(|s| s.state == "activo")
        .count();
    let mut mcp_col = div()
        .flex()
        .flex_col()
        .gap(px(2.))
        .w_full()
        .px(px(16.))
        .py(px(12.))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .w_full()
                .min_w_0()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .min_w_0()
                        .child(icons::icon(IconName::Terminal, 12.0, accent))
                        .child(
                            div()
                                .text_size(px(12.5))
                                .text_color(theme::text())
                                .whitespace_nowrap()
                                .overflow_hidden()
                                .text_ellipsis()
                                .child("Servidores MCP"),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .flex_none()
                        .child(
                            div()
                                .text_size(px(11.))
                                .font_family("Consolas")
                                .text_color(if mcp_total > 0 && mcp_active == mcp_total {
                                    theme::success()
                                } else if mcp_active > 0 {
                                    theme::warning()
                                } else {
                                    theme::text_dim()
                                })
                                .whitespace_nowrap()
                                .child(format!("{mcp_active} activos · {mcp_total} declarados")),
                        )
                        .child(
                            div()
                                .id("mcp-reload")
                                .occlude()
                                .flex_none()
                                .px(px(8.))
                                .py(px(3.))
                                .rounded(px(6.))
                                .border_1()
                                .border_color(gpui::rgba(0xFFFFFF0F))
                                .bg(gpui::rgba(0xFFFFFF0A))
                                .text_size(px(11.))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(accent)
                                .whitespace_nowrap()
                                .cursor_pointer()
                                .hover(|s| s.bg(theme::hover_row()))
                                .on_click(cx.listener(
                                    |this: &mut AppView, _: &ClickEvent, _window, cx| {
                                        this.reload_mcp(cx);
                                        cx.notify();
                                    },
                                ))
                                .child("Recargar MCP"),
                        ),
                ),
        );
    if state.mcp_servers.is_empty() {
        mcp_col = mcp_col.child(
            div()
                .text_size(px(11.5))
                .text_color(theme::text_faint())
                .whitespace_normal()
                .child("Sin servidores MCP declarados. Crea .kitsune/mcp.json (lista de servidores o {\"servers\":[...]}) o declara servidores en .kitsune/plugins/<nombre>/plugin.json. Si el workspace no es confiable, activa «Confiar en este workspace» para cargarlos."),
        );
    } else {
        for server in &state.mcp_servers {
            let disabled = state.disabled_mcp_servers.iter().any(|n| n == &server.name);
            let (dot_color, status_text, status_color) = match server.state.as_str() {
                "activo" => (
                    theme::success(),
                    format!("activo · {} tools", server.tools.len()),
                    theme::success(),
                ),
                "error" => (theme::warning(), "error".to_string(), theme::danger()),
                _ => (
                    theme::text_faint(),
                    "inactivo".to_string(),
                    theme::text_dim(),
                ),
            };
            let toggle_name = server.name.clone();
            let mut server_block = div().flex().flex_col().w_full().min_w_0().child(
                div()
                    .id(SharedString::from(format!("mcp-server-{}", server.name)))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .w_full()
                    .min_w_0()
                    .px(px(6.))
                    .py(px(7.))
                    .rounded(px(7.))
                    .hover(|s| s.bg(theme::hover_row()))
                    .child(
                        div()
                            .w(px(7.))
                            .h(px(7.))
                            .flex_none()
                            .rounded(px(999.))
                            .bg(dot_color),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(1.))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.))
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(if disabled {
                                                theme::text_dim()
                                            } else {
                                                theme::text()
                                            })
                                            .whitespace_nowrap()
                                            .overflow_hidden()
                                            .text_ellipsis()
                                            .child(server.name.clone()),
                                    )
                                    .child(
                                        div()
                                            .flex_none()
                                            .text_size(px(11.))
                                            .font_family("Consolas")
                                            .text_color(status_color)
                                            .whitespace_nowrap()
                                            .child(status_text),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .font_family("Consolas")
                                    .text_color(theme::text_faint())
                                    .whitespace_nowrap()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .child(format!("{} · {}", server.command, server.source)),
                            )
                            .when(server.error.is_some(), |el| {
                                el.child(
                                    div()
                                        .text_size(px(10.5))
                                        .text_color(theme::warning())
                                        .whitespace_nowrap()
                                        .overflow_hidden()
                                        .text_ellipsis()
                                        .child(format!(
                                            "error: {}",
                                            truncate_chars(
                                                server.error.as_deref().unwrap_or(""),
                                                110
                                            )
                                        )),
                                )
                            }),
                    )
                    .child(switch(
                        SharedString::from(format!("mcp-toggle-{}", server.name)),
                        !disabled,
                        theme::success(),
                        cx,
                        move |this, _window, cx| this.toggle_mcp_server(&toggle_name, cx),
                    )),
            );
            // Herramientas expuestas por el servidor (solo si está activo y habilitado).
            if server.enabled && server.state == "activo" && !server.tools.is_empty() {
                for tool in server.tools.iter().take(40) {
                    let tool_full = tool.full_name.clone();
                    let tool_switch_full = tool.full_name.clone();
                    let tool_disabled = state.is_tool_disabled(&tool.full_name);
                    let desc = truncate_chars(&tool.description, 84);
                    server_block = server_block.child(
                        div()
                            .id(SharedString::from(format!("mcp-tool-{}", tool.full_name)))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(7.))
                            .w_full()
                            .min_w_0()
                            .pl(px(28.))
                            .pr(px(6.))
                            .py(px(4.))
                            .rounded(px(6.))
                            .cursor_pointer()
                            .hover(|s| s.bg(theme::hover_row()))
                            .on_click(cx.listener(
                                move |this: &mut AppView, _: &ClickEvent, _window, cx| {
                                    this.toggle_tool_enabled(&tool_full, cx);
                                },
                            ))
                            .child(icons::icon(
                                IconName::Terminal,
                                11.0,
                                if tool_disabled {
                                    theme::text_dim()
                                } else {
                                    accent
                                },
                            ))
                            .child(
                                div()
                                    .w(px(168.))
                                    .flex_none()
                                    .text_size(px(11.))
                                    .font_family("Consolas")
                                    .text_color(if tool_disabled {
                                        theme::text_dim()
                                    } else {
                                        theme::text()
                                    })
                                    .whitespace_nowrap()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .child(tool.full_name.clone()),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(10.5))
                                    .text_color(theme::text_faint())
                                    .whitespace_nowrap()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .child(desc),
                            )
                            .child(switch(
                                SharedString::from(format!("mcp-tool-switch-{}", tool.full_name)),
                                !tool_disabled,
                                theme::success(),
                                cx,
                                move |this, _window, cx| {
                                    this.toggle_tool_enabled(&tool_switch_full, cx)
                                },
                            )),
                    );
                }
                if server.tools.len() > 40 {
                    server_block = server_block.child(
                        div()
                            .pl(px(28.))
                            .pr(px(6.))
                            .py(px(3.))
                            .text_size(px(10.5))
                            .text_color(theme::text_faint())
                            .child(format!("… y {} herramientas más", server.tools.len() - 40)),
                    );
                }
            }
            mcp_col = mcp_col.child(server_block);
        }
    }
    rows.push(mcp_col.into_any_element());

    // ---------------- Plugins ----------------
    // Descubiertos en .kitsune/plugins/<nombre>/plugin.json.
    let plugins = crate::plugins::discover(&state.workspace, &state.disabled_plugins);
    let mut plugins_col = div()
        .flex()
        .flex_col()
        .gap(px(2.))
        .w_full()
        .px(px(16.))
        .py(px(12.))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .w_full()
                .min_w_0()
                .child(icons::icon(IconName::Layers, 12.0, accent))
                .child(
                    div()
                        .text_size(px(12.5))
                        .text_color(theme::text())
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .text_ellipsis()
                        .child(format!("Plugins ({})", plugins.len())),
                ),
        );
    if plugins.is_empty() {
        plugins_col = plugins_col.child(
            div()
                .text_size(px(11.5))
                .text_color(theme::text_faint())
                .whitespace_normal()
                .child("Sin plugins. Añade .kitsune/plugins/<nombre>/plugin.json con commands/, skills/ y/o servidores mcp (los comandos aparecen en /, las skills en /skill y los servidores MCP en la lista superior; estos requieren un workspace confiable)."),
        );
    } else {
        for plugin in &plugins {
            let row_name = plugin.name.clone();
            let toggle_name = plugin.name.clone();
            let enabled = plugin.enabled;
            let mut plugin_col = div()
                .flex()
                .flex_col()
                .gap(px(1.))
                .flex_1()
                .min_w_0()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .min_w_0()
                        .child(
                            div()
                                .text_size(px(12.))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(if enabled {
                                    theme::text()
                                } else {
                                    theme::text_dim()
                                })
                                .whitespace_nowrap()
                                .overflow_hidden()
                                .text_ellipsis()
                                .child(plugin.name.clone()),
                        )
                        .when(!plugin.version.trim().is_empty(), |el| {
                            el.child(
                                div()
                                    .flex_none()
                                    .px(px(5.))
                                    .py(px(1.))
                                    .rounded(px(4.))
                                    .bg(gpui::rgba(0xFFFFFF0A))
                                    .text_size(px(10.))
                                    .font_family("Consolas")
                                    .text_color(theme::text_faint())
                                    .whitespace_nowrap()
                                    .child(format!("v{}", plugin.version.trim())),
                            )
                        }),
                );
            if !plugin.description.trim().is_empty() {
                plugin_col = plugin_col.child(
                    div()
                        .text_size(px(11.))
                        .text_color(theme::text_faint())
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .text_ellipsis()
                        .child(plugin.description.clone()),
                );
            }
            plugin_col = plugin_col.child(
                div()
                    .text_size(px(10.5))
                    .font_family("Consolas")
                    .text_color(theme::text_dim())
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .text_ellipsis()
                    .child(format!(
                        "{} comandos · {} skills · {} MCP",
                        plugin.commands, plugin.skills, plugin.mcp_servers
                    )),
            );
            if !plugin.errors.is_empty() {
                plugin_col = plugin_col.child(
                    div()
                        .text_size(px(10.5))
                        .text_color(theme::warning())
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .text_ellipsis()
                        .child(format!(
                            "errores: {}",
                            truncate_chars(&plugin.errors.join("; "), 110)
                        )),
                );
            }
            plugins_col = plugins_col.child(
                div()
                    .id(SharedString::from(format!("plugin-{}", plugin.name)))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .w_full()
                    .min_w_0()
                    .px(px(6.))
                    .py(px(7.))
                    .rounded(px(7.))
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::hover_row()))
                    .on_click(cx.listener(
                        move |this: &mut AppView, _: &ClickEvent, _window, cx| {
                            this.toggle_plugin(&row_name, cx);
                        },
                    ))
                    .child(plugin_col)
                    .child(switch(
                        SharedString::from(format!("plugin-toggle-{}", plugin.name)),
                        enabled,
                        theme::success(),
                        cx,
                        move |this, _window, cx| this.toggle_plugin(&toggle_name, cx),
                    )),
            );
        }
    }
    rows.push(plugins_col.into_any_element());

    rows
}

// ===========================================================================
// Memoria y aprendizaje (propuestas, memoria persistente y skills)
// ===========================================================================

/// Etiqueta compacta monoespaciada usada en las filas de Memoria y aprendizaje.
fn tag_chip(label: impl Into<String>, color: Rgba) -> AnyElement {
    div()
        .flex_none()
        .px(px(6.))
        .py(px(2.))
        .rounded(px(5.))
        .bg(gpui::rgba(0xFFFFFF0A))
        .border_1()
        .border_color(gpui::rgba(0xFFFFFF0F))
        .font_family("Consolas")
        .text_size(px(10.))
        .text_color(color)
        .whitespace_nowrap()
        .child(label.into())
        .into_any_element()
}

/// Botón de acción compacto con id dinámico (aprobar/rechazar/abrir/borrar).
fn action_chip<F>(
    id: SharedString,
    label: &'static str,
    color: Rgba,
    cx: &mut Context<AppView>,
    on_click: F,
) -> AnyElement
where
    F: Fn(&mut AppView, &mut Window, &mut Context<AppView>) + 'static,
{
    div()
        .id(id)
        .flex_none()
        .px(px(9.))
        .py(px(4.))
        .rounded(px(7.))
        .bg(gpui::rgba(0xFFFFFF0A))
        .border_1()
        .border_color(gpui::rgba(0xFFFFFF0F))
        .text_size(px(11.))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(color)
        .whitespace_nowrap()
        .cursor_pointer()
        .hover(|s| s.bg(theme::hover_row()))
        .on_click(
            cx.listener(move |this: &mut AppView, _: &ClickEvent, window, cx| {
                on_click(this, window, cx);
            }),
        )
        .child(label)
        .into_any_element()
}

/// Cabecera de bloque dentro de la sección Memoria y aprendizaje.
fn memory_block_header(title: impl Into<String>) -> Div {
    div()
        .text_size(px(12.5))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(theme::text())
        .whitespace_nowrap()
        .overflow_hidden()
        .text_ellipsis()
        .child(title.into())
}

fn memory_rows(view: &AppView, cx: &mut Context<AppView>) -> Vec<AnyElement> {
    let mut rows: Vec<AnyElement> = Vec::new();

    // ---------------- Propuestas pendientes ----------------
    let pending = crate::proposals::list_pending(&view.state_dir);
    let mut proposals_col = div()
        .flex()
        .flex_col()
        .gap(px(8.))
        .w_full()
        .px(px(16.))
        .py(px(12.))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .w_full()
                .min_w_0()
                .child(memory_block_header(format!(
                    "Propuestas pendientes ({})",
                    pending.len()
                ))),
        );
    if pending.is_empty() {
        proposals_col = proposals_col.child(
            div()
                .text_size(px(11.5))
                .text_color(theme::text_faint())
                .whitespace_normal()
                .child("Sin propuestas pendientes. El agente propondrá skills o recuerdos al cerrar tareas verificadas o usando propose_learning."),
        );
    } else {
        for p in pending.iter().take(20) {
            let (kind_label, kind_color) = match &p.kind {
                crate::proposals::ProposalKind::Skill => ("SKILL", theme::fire()),
                crate::proposals::ProposalKind::Memory => ("MEMORIA", theme::success()),
            };
            let scope = if p.scope.trim().is_empty() {
                "global"
            } else {
                p.scope.trim()
            };
            let approve_id = p.id.clone();
            let reject_id = p.id.clone();

            let mut card = div()
                .id(SharedString::from(format!("proposal-card-{}", p.id)))
                .flex()
                .flex_col()
                .gap(px(6.))
                .w_full()
                .min_w_0()
                .p(px(10.))
                .rounded(px(10.))
                .bg(theme::code_bg())
                .border_1()
                .border_color(theme::border())
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(7.))
                        .w_full()
                        .min_w_0()
                        .child(tag_chip(kind_label, kind_color))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(12.5))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme::text())
                                .whitespace_nowrap()
                                .overflow_hidden()
                                .text_ellipsis()
                                .child(p.name.clone()),
                        )
                        .child(tag_chip(scope, theme::text_faint())),
                );
            if !p.description.trim().is_empty() {
                card = card.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .text_size(px(12.))
                        .text_color(theme::text_muted())
                        .whitespace_normal()
                        .child(p.description.clone()),
                );
            }
            if !p.when_to_use.trim().is_empty() {
                card = card.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .text_size(px(11.))
                        .text_color(theme::text_faint())
                        .whitespace_normal()
                        .child(format!("Cuándo: {}", truncate_chars(&p.when_to_use, 180))),
                );
            }
            if !p.evidence.is_empty() {
                let evidence = truncate_chars(&p.evidence.join(" · "), 120);
                card = card.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .text_size(px(10.5))
                        .text_color(theme::text_dim())
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .text_ellipsis()
                        .child(format!("Evidencia: {evidence}")),
                );
            }
            if !p.warnings.is_empty() {
                let warnings = truncate_chars(&p.warnings.join(" · "), 120);
                card = card.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(5.))
                        .w_full()
                        .min_w_0()
                        .child(icons::icon(IconName::Warning, 11.0, theme::warning()))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(10.5))
                                .text_color(theme::warning())
                                .whitespace_nowrap()
                                .overflow_hidden()
                                .text_ellipsis()
                                .child(warnings),
                        ),
                );
            }
            card = card.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.))
                    .w_full()
                    .pt(px(2.))
                    .child(action_chip(
                        SharedString::from(format!("proposal-approve-{}", approve_id)),
                        "Aprobar",
                        theme::success(),
                        cx,
                        move |this, _window, cx| {
                            this.approve_proposal(&approve_id, cx);
                            cx.notify();
                        },
                    ))
                    .child(action_chip(
                        SharedString::from(format!("proposal-reject-{}", reject_id)),
                        "Rechazar",
                        theme::warning(),
                        cx,
                        move |this, _window, cx| {
                            this.reject_proposal(&reject_id, cx);
                            cx.notify();
                        },
                    )),
            );
            proposals_col = proposals_col.child(card);
        }
        if pending.len() > 20 {
            proposals_col = proposals_col.child(
                div()
                    .text_size(px(10.5))
                    .text_color(theme::text_faint())
                    .child(format!(
                        "… y {} propuestas más pendientes",
                        pending.len() - 20
                    )),
            );
        }
    }
    rows.push(proposals_col.into_any_element());

    // ---------------- Memoria persistente ----------------
    let items = crate::memory::list_memory(&view.state.workspace, &view.state_dir);
    let mut memory_col = div()
        .flex()
        .flex_col()
        .gap(px(2.))
        .w_full()
        .px(px(16.))
        .py(px(12.))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .w_full()
                .min_w_0()
                .child(memory_block_header(format!(
                    "Memoria persistente ({})",
                    items.len()
                )))
                .child(text_button(
                    "memory-reload",
                    "Recargar contexto",
                    cx,
                    |this, _window, cx| {
                        this.reload_workspace_context(cx);
                    },
                )),
        );
    if items.is_empty() {
        memory_col = memory_col.child(
            div()
                .pt(px(4.))
                .text_size(px(11.5))
                .text_color(theme::text_faint())
                .whitespace_normal()
                .child("Sin recuerdos guardados todavía. Usa la herramienta memory o aprueba una propuesta."),
        );
    } else {
        for item in items.iter().take(60) {
            let scope = if item.scope.trim().is_empty() {
                if item.project { "proyecto" } else { "global" }
            } else {
                item.scope.trim()
            };
            let source = if item.source.trim().is_empty() {
                "manual"
            } else {
                item.source.trim()
            };
            let path = item.path.clone();
            memory_col = memory_col.child(
                div()
                    .id(SharedString::from(format!("memory-row-{}", item.id)))
                    .flex()
                    .flex_row()
                    .items_start()
                    .gap(px(8.))
                    .w_full()
                    .min_w_0()
                    .px(px(6.))
                    .py(px(6.))
                    .rounded(px(7.))
                    .hover(|s| s.bg(theme::hover_row()))
                    .child(tag_chip(scope, theme::text_faint()))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(12.))
                            .text_color(theme::text_muted())
                            .whitespace_normal()
                            .child(item.text.clone()),
                    )
                    .child(tag_chip(source, theme::text_dim()))
                    .child(
                        div()
                            .id(SharedString::from(format!("memory-delete-{}", item.id)))
                            .flex_none()
                            .px(px(7.))
                            .py(px(3.))
                            .rounded(px(6.))
                            .text_size(px(11.))
                            .text_color(theme::danger())
                            .whitespace_nowrap()
                            .cursor_pointer()
                            .hover(|s| s.bg(theme::hover_row()).text_color(theme::warning()))
                            .on_click(cx.listener(
                                move |this: &mut AppView, _: &ClickEvent, _window, cx| {
                                    this.delete_memory_item(&path, cx);
                                    cx.notify();
                                },
                            ))
                            .child("Borrar"),
                    ),
            );
        }
        if items.len() > 60 {
            memory_col = memory_col.child(
                div()
                    .px(px(6.))
                    .pt(px(4.))
                    .text_size(px(10.5))
                    .text_color(theme::text_faint())
                    .child(format!("… y {} recuerdos más", items.len() - 60)),
            );
        }
    }
    rows.push(memory_col.into_any_element());

    // ---------------- Skills instaladas ----------------
    let skills = crate::skills::load_skills(&view.state.workspace, &view.state_dir);
    let mut skills_col = div()
        .flex()
        .flex_col()
        .gap(px(2.))
        .w_full()
        .px(px(16.))
        .py(px(12.))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .w_full()
                .min_w_0()
                .child(memory_block_header(format!(
                    "Skills instaladas ({})",
                    skills.len()
                ))),
        );
    if skills.is_empty() {
        skills_col = skills_col.child(
            div()
                .pt(px(4.))
                .text_size(px(11.5))
                .text_color(theme::text_faint())
                .whitespace_normal()
                .child(r"Sin skills instaladas. Crea .kitsune/skills/<nombre>/SKILL.md (proyecto) o %USERPROFILE%\.kitsune\skills/<nombre>/SKILL.md (global), o aprueba una propuesta."),
        );
    } else {
        for (meta, _body) in skills.iter().take(40) {
            let is_project = matches!(&meta.source, crate::skills::SkillSource::Project);
            let source_label = if is_project { "proyecto" } else { "global" };
            let open_path = meta.path.to_string_lossy().into_owned();
            let delete_name = meta.name.clone();
            let skill_name = meta.name.clone();

            let mut row = div()
                .id(SharedString::from(format!("skill-row-{}", meta.name)))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .w_full()
                .min_w_0()
                .px(px(6.))
                .py(px(7.))
                .rounded(px(7.))
                .hover(|s| s.bg(theme::hover_row()))
                .child(tag_chip(source_label, theme::text_faint()))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.))
                                .w_full()
                                .min_w_0()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_size(px(12.))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(theme::text())
                                        .whitespace_nowrap()
                                        .overflow_hidden()
                                        .text_ellipsis()
                                        .child(skill_name),
                                )
                                .when(!meta.problems.is_empty(), |el| {
                                    el.child(tag_chip(
                                        format!(
                                            "⚠ {}",
                                            truncate_chars(&meta.problems.join(" · "), 48)
                                        ),
                                        theme::warning(),
                                    ))
                                }),
                        )
                        .when(!meta.description.trim().is_empty(), |el| {
                            el.child(
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .text_size(px(11.))
                                    .text_color(theme::text_faint())
                                    .whitespace_nowrap()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .child(meta.description.clone()),
                            )
                        })
                        .when(!meta.when_to_use.trim().is_empty(), |el| {
                            el.child(
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .text_size(px(10.5))
                                    .text_color(theme::text_dim())
                                    .whitespace_nowrap()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .child(format!(
                                        "Cuándo: {}",
                                        truncate_chars(&meta.when_to_use, 110)
                                    )),
                            )
                        }),
                );
            if is_project {
                row = row.child(action_chip(
                    SharedString::from(format!("skill-open-{}", meta.name)),
                    "Abrir",
                    theme::accent(),
                    cx,
                    move |this, _window, cx| {
                        this.open_inspector_file(&open_path, false, cx);
                        cx.notify();
                    },
                ));
            }
            row = row.child(action_chip(
                SharedString::from(format!("skill-delete-{}", meta.name)),
                "Borrar",
                theme::danger(),
                cx,
                move |this, _window, cx| {
                    this.delete_skill_by_name(&delete_name, cx);
                    cx.notify();
                },
            ));
            skills_col = skills_col.child(row);
        }
        if skills.len() > 40 {
            skills_col = skills_col.child(
                div()
                    .px(px(6.))
                    .pt(px(4.))
                    .text_size(px(10.5))
                    .text_color(theme::text_faint())
                    .child(format!("… y {} skills más", skills.len() - 40)),
            );
        }
    }
    rows.push(skills_col.into_any_element());

    rows
}

// ===========================================================================
// Atajos
// ===========================================================================

fn shortcuts_rows() -> Vec<AnyElement> {
    let shortcuts: [(&str, &str); 16] = [
        ("Ctrl+P", "Abrir la paleta de comandos"),
        (
            "Ctrl+T / Ctrl+N",
            "Nueva sesión (guarda la actual como pestaña; si está vacía vuelve a la bienvenida)",
        ),
        (
            "Ctrl+W",
            "Cerrar la pestaña activa (si es la última, vuelve a la bienvenida)",
        ),
        (
            "Ctrl+Tab / Ctrl+Shift+Tab",
            "Cambiar a la pestaña siguiente o anterior",
        ),
        ("Ctrl+E", "Mostrar u ocultar el Inspector derecho"),
        ("Ctrl+,", "Abrir o cerrar esta vista de Ajustes"),
        ("Ctrl+B", "Mostrar u ocultar la barra lateral opcional"),
        ("Ctrl+O", "Compactar el contexto manualmente"),
        ("Tab", "Alternar PLAN / BUILD (input vacío)"),
        ("/", "Autocompletado de comandos en el composer"),
        ("@", "Mencionar archivos del workspace con bfd"),
        ("↑ ↓", "Navegar paleta, comandos `/` y menciones `@`"),
        ("Enter", "Enviar mensaje o aceptar la sugerencia activa"),
        ("Shift+Enter", "Nueva línea en el composer"),
        ("Esc", "Cerrar modal o detener el turno en curso"),
        ("Ctrl+.", "Detener el turno en curso"),
    ];
    shortcuts
        .iter()
        .map(|(keys, desc)| {
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(12.))
                .w_full()
                .px(px(16.))
                .py(px(8.))
                .hover(|s| s.bg(theme::hover_row()))
                .child(
                    div()
                        .flex_none()
                        .text_size(px(11.5))
                        .font_family("Consolas")
                        .text_color(theme::text_muted())
                        .whitespace_nowrap()
                        .child(*keys),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(12.))
                        .text_color(theme::text_muted())
                        .whitespace_normal()
                        .child(*desc),
                )
                .into_any_element()
        })
        .collect()
}

// ===========================================================================
// Controles reutilizables
// ===========================================================================

fn field_col(label: &str, hint: &str, input: &Entity<InputState>) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(5.))
        .flex_1()
        .min_w_0()
        .child(
            div()
                .text_size(px(11.5))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme::text_muted())
                .child(label.to_string()),
        )
        .child(input_well(input))
        .child(
            div()
                .text_size(px(11.))
                .text_color(theme::text_dim())
                .whitespace_normal()
                .child(hint.to_string()),
        )
}

fn field_block(label: &str, hint: &str, input: &Entity<InputState>) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(5.))
        .w_full()
        .child(
            div()
                .text_size(px(11.5))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme::text_muted())
                .child(label.to_string()),
        )
        .child(input_well(input))
        .child(
            div()
                .text_size(px(11.))
                .text_color(theme::text_dim())
                .whitespace_normal()
                .child(hint.to_string()),
        )
}

fn switch<F>(
    id: impl Into<SharedString>,
    on: bool,
    accent: Rgba,
    cx: &mut Context<AppView>,
    on_toggle: F,
) -> AnyElement
where
    F: Fn(&mut AppView, &mut Window, &mut Context<AppView>) + 'static,
{
    div()
        .id(id.into())
        .occlude()
        .flex()
        .flex_row()
        .items_center()
        .w(px(34.))
        .h(px(19.))
        .p(px(2.))
        .rounded(px(999.))
        .bg(if on { accent } else { gpui::rgba(0xFFFFFF14) })
        .when(on, |el| el.justify_end())
        .cursor_pointer()
        .hover(|s| s.opacity(0.88))
        .on_click(
            cx.listener(move |this: &mut AppView, _: &ClickEvent, window, cx| {
                // Evita que el clic burbujee a la fila contenedora (que también
                // alterna el mismo ajuste) y lo dispare dos veces.
                cx.stop_propagation();
                on_toggle(this, window, cx);
            }),
        )
        .child(div().w(px(15.)).h(px(15.)).rounded(px(999.)).bg(if on {
            theme::text()
        } else {
            theme::text_muted()
        }))
        .into_any_element()
}

fn choice_button<F>(
    id: &'static str,
    label: &'static str,
    active: bool,
    accent: Rgba,
    cx: &mut Context<AppView>,
    on_click: F,
) -> AnyElement
where
    F: Fn(&mut AppView, &mut Window, &mut Context<AppView>) + 'static,
{
    div()
        .id(id)
        .px(px(10.))
        .py(px(5.))
        .rounded(px(8.))
        .when(active, |el| el.bg(gpui::rgba(0xFFFFFF0D)))
        .cursor_pointer()
        .hover(|s| s.bg(theme::hover_row()))
        .on_click(
            cx.listener(move |this: &mut AppView, _: &ClickEvent, window, cx| {
                on_click(this, window, cx);
            }),
        )
        .child(
            div()
                .text_size(px(12.))
                .font_weight(if active {
                    gpui::FontWeight::SEMIBOLD
                } else {
                    gpui::FontWeight::NORMAL
                })
                .text_color(if active { accent } else { theme::text_muted() })
                .child(label),
        )
        .into_any_element()
}

fn text_button<F>(
    id: &'static str,
    label: &'static str,
    cx: &mut Context<AppView>,
    on_click: F,
) -> AnyElement
where
    F: Fn(&mut AppView, &mut Window, &mut Context<AppView>) + 'static,
{
    div()
        .id(id)
        .px(px(9.))
        .py(px(5.))
        .rounded(px(8.))
        .text_size(px(12.))
        .text_color(theme::text_muted())
        .cursor_pointer()
        .hover(|s| s.bg(theme::hover_row()).text_color(theme::text()))
        .on_click(
            cx.listener(move |this: &mut AppView, _: &ClickEvent, window, cx| {
                on_click(this, window, cx);
            }),
        )
        .child(label)
        .into_any_element()
}

fn fire_button<F>(
    id: &'static str,
    label: &'static str,
    icon: IconName,
    cx: &mut Context<AppView>,
    on_click: F,
) -> AnyElement
where
    F: Fn(&mut AppView, &mut Window, &mut Context<AppView>) + 'static,
{
    div()
        .id(id)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.))
        .px(px(11.))
        .py(px(6.))
        .rounded(px(9.))
        .bg(theme::fire_soft())
        .text_size(px(12.))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(theme::ember_text())
        .cursor_pointer()
        .hover(|s| s.bg(theme::fire_hover()))
        .on_click(
            cx.listener(move |this: &mut AppView, _: &ClickEvent, window, cx| {
                on_click(this, window, cx);
            }),
        )
        .child(icons::icon(icon, 12.0, theme::ember_text()))
        .child(label)
        .into_any_element()
}
