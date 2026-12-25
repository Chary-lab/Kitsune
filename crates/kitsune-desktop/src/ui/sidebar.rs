//! Barra lateral opcional (240px, oculta por defecto; Ctrl+B o Ajustes →
//! Apariencia): sesiones, workspace, salud Blood y reglas/skills activas.
//! Diseño limpio sin cajas anidadas, coherente con el cristal ahumado.

use gpui::{
    AnyElement, ClickEvent, Context, IntoElement, ParentElement, SharedString, Styled, Window, div,
    prelude::*, px,
};

use crate::app::AppView;
use crate::theme;
use crate::ui::icons::{self, IconName};
use crate::ui::{format_cost, format_tokens, input_well, key_chip, row_divider, truncate_chars};

pub fn render(view: &AppView, cx: &mut Context<AppView>) -> AnyElement {
    let state = &view.state;
    let plan = state.agent_mode.is_plan();
    let folder = state
        .workspace
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "workspace".to_string());
    let workspace = view.workspace_text.clone();
    let model_label = state.current_model_label();
    let stop_text = state
        .last_stop
        .map(|s| s.label().to_string())
        .unwrap_or_else(|| "sin turnos aún".to_string());

    let mut col = div()
        .id("sidebar-scroll")
        .w(theme::SIDEBAR_WIDTH)
        .h_full()
        .flex_none()
        .flex()
        .flex_col()
        .gap(px(14.))
        .p(px(12.))
        .bg(theme::sidebar())
        .border_r_1()
        .border_color(gpui::rgba(0xFFFFFF0D))
        .overflow_y_scroll();

    // ----- Cabecera -----
    col = col.child(
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .w_full()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .child(crate::ui::fox_logo::render(20.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_baseline()
                            .text_size(px(15.))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(div().text_color(theme::text_faint()).child("kits"))
                            .child(div().text_color(theme::text()).child("une")),
                    ),
            )
            .child(
                div()
                    .id("sidebar-collapse")
                    .w(px(26.))
                    .h(px(26.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(7.))
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::hover_row()))
                    .on_click(
                        cx.listener(|this: &mut AppView, _: &ClickEvent, _window, cx| {
                            this.toggle_sidebar();
                            cx.notify();
                        }),
                    )
                    .child(icons::icon(
                        IconName::ChevronLeft,
                        14.0,
                        theme::text_muted(),
                    )),
            ),
    );

    // ----- Nueva sesión -----
    col = col.child(
        div()
            .id("sidebar-new-session")
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.))
            .w_full()
            .px(px(9.))
            .py(px(8.))
            .rounded(px(9.))
            .bg(theme::code_bg())
            .cursor_pointer()
            .hover(|s| s.bg(theme::card_hover()))
            .on_click(
                cx.listener(|this: &mut AppView, _: &ClickEvent, window, cx| {
                    this.new_session(window, cx);
                }),
            )
            .child(icons::icon(IconName::Plus, 14.0, theme::mode_accent(plan)))
            .child(
                div()
                    .flex_1()
                    .text_size(px(12.5))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(theme::text())
                    .child("Nueva sesión"),
            )
            .child(key_chip("Ctrl+T")),
    );

    // ----- Sesiones (buscador + pestañas guardadas) -----
    let mut sessions = div()
        .flex()
        .flex_col()
        .gap(px(6.))
        .w_full()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .w_full()
                .child(section_label("SESIONES"))
                .child(
                    div()
                        .flex_none()
                        .font_family("Consolas")
                        .text_size(px(10.5))
                        .text_color(theme::text_faint())
                        .child(state.tabs.len().to_string()),
                ),
        )
        .child(input_well(&view.session_search_input));

    if state.tabs.is_empty() {
        sessions = sessions.child(
            div()
                .px(px(2.))
                .py(px(2.))
                .text_size(px(11.5))
                .text_color(theme::text_dim())
                .child("Sin sesiones guardadas todavía"),
        );
    } else {
        let indices = state.search_tabs(&state.session_query);
        if indices.is_empty() {
            let needle = truncate_chars(state.session_query.trim(), 22);
            sessions = sessions.child(
                div()
                    .w_full()
                    .min_w_0()
                    .px(px(2.))
                    .py(px(2.))
                    .text_size(px(11.5))
                    .text_color(theme::text_dim())
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .text_ellipsis()
                    .child(format!("Sin resultados para «{needle}»")),
            );
        } else {
            let total = indices.len();
            let visible = 24usize;
            let mut list = div()
                .id("sidebar-sessions-scroll")
                .flex()
                .flex_col()
                .gap(px(1.))
                .w_full()
                .min_w_0()
                .max_h(px(220.))
                .overflow_y_scroll();

            for idx in indices.into_iter().take(visible) {
                let Some(tab) = state.tabs.get(idx) else {
                    continue;
                };
                if view.rename_target == Some(idx) {
                    // Renombrado en línea: well de entrada + ayuda + cancelar.
                    list = list.child(
                        div()
                            .id(SharedString::from(format!(
                                "sidebar-session-rename-row-{}",
                                idx
                            )))
                            .flex()
                            .flex_col()
                            .gap(px(4.))
                            .w_full()
                            .min_w_0()
                            .p(px(4.))
                            .rounded(px(8.))
                            .bg(theme::selected_row())
                            .child(input_well(&view.session_rename_input))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(6.))
                                    .w_full()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_size(px(10.5))
                                            .text_color(theme::text_faint())
                                            .whitespace_nowrap()
                                            .overflow_hidden()
                                            .text_ellipsis()
                                            .child("Enter para guardar · Cancelar para descartar"),
                                    )
                                    .child(
                                        div()
                                            .id(SharedString::from(format!(
                                                "sidebar-session-rename-cancel-{}",
                                                idx
                                            )))
                                            .flex_none()
                                            .occlude()
                                            .px(px(6.))
                                            .py(px(2.))
                                            .rounded(px(5.))
                                            .cursor_pointer()
                                            .text_size(px(10.5))
                                            .text_color(theme::text_muted())
                                            .hover(|s| s.bg(theme::hover_row()))
                                            .on_click(cx.listener(
                                                |this: &mut AppView, _: &ClickEvent, window, cx| {
                                                    cx.stop_propagation();
                                                    this.cancel_rename_session(window, cx);
                                                },
                                            ))
                                            .child("Cancelar"),
                                    ),
                            ),
                    );
                    continue;
                }

                let active = idx == state.active_tab;
                let accent = theme::mode_accent(plan);
                let title = truncate_chars(tab.title.trim(), 30);
                let subtitle = if tab.model_id.trim().is_empty() {
                    format!("modelo global · {} turnos", tab.turns)
                } else {
                    format!(
                        "{} · {} turnos",
                        truncate_chars(tab.model_id.trim(), 18),
                        tab.turns
                    )
                };

                // La zona de título conmuta la pestaña; los botones de acción son
                // hermanos (no hijos) para que su clic nunca dispare `switch_tab`.
                list = list.child(
                    div()
                        .id(SharedString::from(format!("sidebar-session-row-{}", idx)))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(2.))
                        .w_full()
                        .min_w_0()
                        .px(px(4.))
                        .py(px(2.))
                        .rounded(px(8.))
                        .when(active, |el| el.bg(theme::mode_selected_row(plan)))
                        .hover(|s| s.bg(theme::hover_row()))
                        .child(
                            div()
                                .id(SharedString::from(format!("sidebar-session-{}", idx)))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.))
                                .flex_1()
                                .min_w_0()
                                .px(px(4.))
                                .py(px(4.))
                                .rounded(px(6.))
                                .cursor_pointer()
                                .on_click(cx.listener(
                                    move |this: &mut AppView, _: &ClickEvent, window, cx| {
                                        this.switch_tab(idx, window, cx);
                                        cx.notify();
                                    },
                                ))
                                .child(
                                    div()
                                        .flex_none()
                                        .w(px(5.))
                                        .h(px(5.))
                                        .rounded(px(999.))
                                        .bg(if active { accent } else { theme::text_dim() }),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(1.))
                                        .flex_1()
                                        .min_w_0()
                                        .child(
                                            div()
                                                .text_size(px(12.))
                                                .font_weight(if active {
                                                    gpui::FontWeight::SEMIBOLD
                                                } else {
                                                    gpui::FontWeight::NORMAL
                                                })
                                                .text_color(if active {
                                                    theme::text()
                                                } else {
                                                    theme::text_muted()
                                                })
                                                .whitespace_nowrap()
                                                .overflow_hidden()
                                                .text_ellipsis()
                                                .child(title),
                                        )
                                        .child(
                                            div()
                                                .font_family("Consolas")
                                                .text_size(px(10.5))
                                                .text_color(theme::text_faint())
                                                .whitespace_nowrap()
                                                .overflow_hidden()
                                                .text_ellipsis()
                                                .child(subtitle),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!(
                                    "sidebar-session-rename-{}",
                                    idx
                                )))
                                .occlude()
                                .flex_none()
                                .flex()
                                .items_center()
                                .justify_center()
                                .w(px(20.))
                                .h(px(20.))
                                .rounded(px(5.))
                                .cursor_pointer()
                                .hover(|s| s.bg(gpui::rgba(0xFFFFFF14)))
                                .on_click(cx.listener(
                                    move |this: &mut AppView, _: &ClickEvent, window, cx| {
                                        cx.stop_propagation();
                                        this.begin_rename_session(idx, window, cx);
                                        cx.notify();
                                    },
                                ))
                                .child(icons::icon(IconName::Edit, 11.5, theme::text_dim())),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!(
                                    "sidebar-session-delete-{}",
                                    idx
                                )))
                                .occlude()
                                .flex_none()
                                .flex()
                                .items_center()
                                .justify_center()
                                .w(px(20.))
                                .h(px(20.))
                                .rounded(px(5.))
                                .cursor_pointer()
                                .hover(|s| s.bg(theme::danger_bg()))
                                .on_click(cx.listener(
                                    move |this: &mut AppView, _: &ClickEvent, window, cx| {
                                        cx.stop_propagation();
                                        this.delete_session(idx, window, cx);
                                        cx.notify();
                                    },
                                ))
                                .child(icons::icon(IconName::Trash, 11.5, theme::text_dim())),
                        ),
                );
            }

            sessions = sessions.child(list);
            if total > visible {
                sessions = sessions.child(
                    div()
                        .px(px(6.))
                        .text_size(px(10.5))
                        .text_color(theme::text_faint())
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .text_ellipsis()
                        .child(format!("y {} sesión(es) más…", total - visible)),
                );
            }
        }
    }
    col = col.child(sessions).child(row_divider());

    // ----- Workspace -----
    let mut ws = div()
        .flex()
        .flex_col()
        .gap(px(6.))
        .w_full()
        .child(section_label("WORKSPACE"))
        .child(
            div()
                .w_full()
                .min_w_0()
                .text_size(px(12.5))
                .text_color(theme::text())
                .whitespace_nowrap()
                .overflow_hidden()
                .text_ellipsis()
                .child(folder),
        )
        .child(
            div()
                .text_size(px(11.))
                .font_family("Consolas")
                .text_color(theme::text_faint())
                .whitespace_nowrap()
                .overflow_hidden()
                .text_ellipsis()
                .child(workspace.clone()),
        );
    if state.workspace_editor_open {
        ws = ws.child(input_well(&view.workspace_input)).child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(2.))
                .child(ghost_action(
                    "sidebar-browse-workspace",
                    "Examinar",
                    IconName::Folder,
                    theme::text_muted(),
                    cx,
                    |this, window, cx| this.browse_workspace(window, cx),
                ))
                .child(ghost_action(
                    "sidebar-open-workspace",
                    "Abrir",
                    IconName::Folder,
                    theme::text_muted(),
                    cx,
                    |this, window, cx| this.apply_workspace(window, cx),
                ))
                .child(ghost_action(
                    "sidebar-current-dir",
                    "Usar cwd",
                    IconName::Terminal,
                    theme::text_muted(),
                    cx,
                    |this, window, cx| this.use_current_dir_workspace(window, cx),
                )),
        );
    } else {
        ws = ws.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(2.))
                .child(ghost_action(
                    "sidebar-edit-workspace",
                    "Cambiar ruta",
                    IconName::Folder,
                    theme::text_muted(),
                    cx,
                    |this, window, cx| this.toggle_workspace_editor(window, cx),
                ))
                .child(ghost_action(
                    "sidebar-current-dir",
                    "Usar cwd",
                    IconName::Terminal,
                    theme::text_muted(),
                    cx,
                    |this, window, cx| this.use_current_dir_workspace(window, cx),
                )),
        );
    }
    col = col.child(ws).child(row_divider());

    // ----- Sesión -----
    let mut session = div()
        .flex()
        .flex_col()
        .gap(px(6.))
        .w_full()
        .child(section_label(if state.has_active_tab() {
            "SESIÓN ACTUAL"
        } else {
            "SESIÓN"
        }));
    if state.has_active_tab() {
        session = session
            .child(info_row(
                "Estado",
                if state.busy { "trabajando…" } else { "lista" },
                if state.busy {
                    theme::mode_accent(state.agent_mode.is_plan())
                } else {
                    theme::text_muted()
                },
            ))
            .child(info_row("Modelo", &model_label, theme::text_muted()))
            .child(info_row(
                "Turnos",
                &format!("{} · pasos {}", state.turns, state.last_iterations),
                theme::text_muted(),
            ))
            .child(info_row(
                "Contexto",
                &format!(
                    "{:.0}% · {} / {}",
                    state.context_percent(),
                    format_tokens(state.telemetry.context_tokens),
                    format_tokens(state.telemetry.context_window.max(1))
                ),
                if state.context_percent() > 60.0 {
                    theme::warning()
                } else {
                    theme::text_muted()
                },
            ))
            .child(info_row(
                "Coste",
                &format!(
                    "{} · ahorro {} tok",
                    format_cost(state.telemetry.session_cost_usd),
                    format_tokens(state.saved_tokens())
                ),
                theme::text_muted(),
            ))
            .when(state.turns > 0, |el| {
                el.child(info_row("Último estado", &stop_text, theme::text_faint()))
            });
    } else {
        // Bienvenida sin pestañas: nada de contadores en cero; solo el modelo
        // activo y una guía breve.
        session = session
            .child(info_row(
                "Estado",
                "bienvenida · sin sesión",
                theme::text_faint(),
            ))
            .child(info_row("Modelo", &model_label, theme::text_muted()))
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(theme::text_dim())
                    .whitespace_normal()
                    .child("Envía un prompt para abrir tu primera pestaña de sesión."),
            );
    }
    col = col.child(session).child(row_divider());

    // ----- Blood -----
    let mut blood = div().flex().flex_col().gap(px(5.)).w_full().child(
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.))
            .child(icons::icon(IconName::Flame, 12.0, theme::text_muted()))
            .child(section_label("BLOOD")),
    );
    for part in state.blood_summary.split('·') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let name = part.split_whitespace().next().unwrap_or(part).to_string();
        let available = part.contains('✓');
        let fallback = part.contains("fallback");
        let (color, status) = if available {
            (theme::success(), "nativo")
        } else if fallback {
            (theme::text_faint(), "fallback Rust")
        } else {
            (theme::text_dim(), "no detectado")
        };
        blood = blood.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(7.))
                .px(px(2.))
                .py(px(1.))
                .child(div().w(px(5.)).h(px(5.)).rounded(px(999.)).bg(color))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(11.5))
                        .font_family("Consolas")
                        .text_color(theme::text_muted())
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .text_ellipsis()
                        .child(name),
                )
                .child(div().text_size(px(11.)).text_color(color).child(status)),
        );
    }
    col = col.child(blood).child(row_divider());

    // ----- Reglas & Skills (plegable) -----
    let skill_count = state.active_skills();
    let mut rules = div().flex().flex_col().gap(px(4.)).w_full().child(
        div()
            .id("sidebar-rules-toggle")
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.))
            .px(px(4.))
            .py(px(4.))
            .rounded(px(7.))
            .cursor_pointer()
            .hover(|s| s.bg(theme::hover_row()))
            .on_click(
                cx.listener(|this: &mut AppView, _: &ClickEvent, _window, cx| {
                    this.toggle_rules_block();
                    cx.notify();
                }),
            )
            .child(icons::icon(
                if state.rules_expanded {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                },
                12.0,
                theme::text_dim(),
            ))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(11.5))
                    .text_color(theme::text_muted())
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .text_ellipsis()
                    .child(format!(
                        "Reglas & Skills ({}) · activas {}",
                        state.rule_files.len(),
                        skill_count
                    )),
            ),
    );
    if state.rules_expanded {
        if state.rule_files.is_empty() {
            rules = rules.child(
                div()
                    .px(px(6.))
                    .py(px(2.))
                    .text_size(px(11.))
                    .text_color(theme::text_dim())
                    .child("Sin AGENTS.md ni SKILL.md en este workspace."),
            );
        }
        for (idx, file) in state.rule_files.iter().enumerate() {
            let path = file.clone();
            rules = rules.child(
                div()
                    .id(SharedString::from(format!("sidebar-rule-{idx}")))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.))
                    .px(px(6.))
                    .py(px(4.))
                    .rounded(px(6.))
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::hover_row()))
                    .on_click(cx.listener(
                        move |this: &mut AppView, _: &ClickEvent, _window, cx| {
                            this.open_inspector_file(&path, false, cx);
                        },
                    ))
                    .child(icons::icon(IconName::File, 11.0, theme::text_faint()))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(11.))
                            .font_family("Consolas")
                            .text_color(theme::text_muted())
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .text_ellipsis()
                            .child(file.clone()),
                    ),
            );
        }
    }
    col = col.child(rules);

    col = col.child(div().flex_1());

    // ----- Pie: Ajustes y atajos -----
    col = col
        .child(
            div()
                .id("sidebar-settings")
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .w_full()
                .px(px(8.))
                .py(px(7.))
                .rounded(px(8.))
                .cursor_pointer()
                .when(state.settings_open, |el| el.bg(theme::selected_row()))
                .hover(|s| s.bg(theme::hover_row()))
                .on_click(
                    cx.listener(|this: &mut AppView, _: &ClickEvent, window, cx| {
                        this.toggle_settings(window, cx);
                    }),
                )
                .child(icons::icon(
                    IconName::Settings,
                    14.0,
                    if state.settings_open {
                        theme::mode_accent(plan)
                    } else {
                        theme::text_muted()
                    },
                ))
                .child(
                    div()
                        .flex_1()
                        .text_size(px(12.5))
                        .text_color(if state.settings_open {
                            theme::text()
                        } else {
                            theme::text_muted()
                        })
                        .child("Ajustes"),
                )
                .child(key_chip("Ctrl+,")),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(2.))
                .w_full()
                .min_w_0()
                .text_size(px(11.))
                .text_color(theme::text_dim())
                .child(shortcut_line(
                    "Ctrl+T sesión · Ctrl+P paleta · Ctrl+, ajustes",
                ))
                .child(shortcut_line("Ctrl+E inspector · Ctrl+O compactar"))
                .child(shortcut_line("Tab (input vacío) alterna PLAN/BUILD"))
                .child(shortcut_line("@ archivos · / comandos")),
        );

    col.into_any_element()
}

fn shortcut_line(text: &'static str) -> AnyElement {
    div()
        .w_full()
        .min_w_0()
        .whitespace_nowrap()
        .overflow_hidden()
        .text_ellipsis()
        .child(text)
        .into_any_element()
}

fn section_label(text: &str) -> AnyElement {
    div()
        .text_size(px(10.5))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(theme::text_dim())
        .child(text.to_string())
        .into_any_element()
}

fn info_row(label: &str, value: &str, value_color: gpui::Rgba) -> AnyElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.))
        .w_full()
        .child(
            div()
                .flex_none()
                .text_size(px(11.5))
                .text_color(theme::text_faint())
                .child(label.to_string()),
        )
        .child(
            div()
                .min_w_0()
                .text_size(px(11.5))
                .text_color(value_color)
                .whitespace_nowrap()
                .overflow_hidden()
                .text_ellipsis()
                .child(value.to_string()),
        )
        .into_any_element()
}

fn ghost_action<F>(
    id: &'static str,
    label: &'static str,
    icon: IconName,
    color: gpui::Rgba,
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
        .gap(px(5.))
        .px(px(6.))
        .py(px(4.))
        .rounded(px(7.))
        .cursor_pointer()
        .hover(|s| s.bg(theme::hover_row()))
        .on_click(
            cx.listener(move |this: &mut AppView, _: &ClickEvent, window, cx| {
                on_click(this, window, cx);
            }),
        )
        .child(icons::icon(icon, 12.0, color))
        .child(div().text_size(px(11.5)).text_color(color).child(label))
        .into_any_element()
}
