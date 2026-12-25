//! Panel Inspector derecho (Ctrl+E): pestañas de archivos abiertos,
//! visor con numeración de líneas y diff enriquecido unificado / lado a lado.

use gpui::{
    AnyElement, ClickEvent, Context, Div, IntoElement, ParentElement, Rgba, SharedString, Styled,
    div, prelude::*, px, rgba,
};
use gpui_component::input::Input;

use crate::app::AppView;
use crate::diff_util::{DiffOp, diff_lines};
use crate::theme;
use crate::ui::icons::{self, IconName};
use crate::ui::truncate_chars;

const MAX_DIFF_LINES: usize = 1400;
const MAX_CODE_LINES: usize = 1600;
const MONO_FONT: &str = "Consolas";

pub fn render(view: &AppView, cx: &mut Context<AppView>) -> AnyElement {
    let state = &view.state;
    if !state.inspector_open {
        return div().into_any_element();
    }
    let plan = state.agent_mode.is_plan();
    let mut panel = div()
        .w(theme::INSPECTOR_WIDTH)
        .h_full()
        .flex_none()
        .flex()
        .flex_col()
        .bg(theme::inspector())
        .border_l_1()
        .border_color(theme::border())
        .overflow_hidden();

    // ----- Cabecera -----
    let quick_open = state.inspector_quick_open;
    panel = panel.child(
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(10.))
            .w_full()
            .px(px(12.))
            .py(px(10.))
            .border_b_1()
            .border_color(theme::border())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(9.))
                    .flex_1()
                    .min_w_0()
                    .child(crate::ui::fox_logo::render(18.0))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(1.))
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme::text())
                                    .whitespace_nowrap()
                                    .child("Inspector"),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(theme::text_faint())
                                    .whitespace_nowrap()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .child("Archivos y diffs del workspace"),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.))
                    .flex_none()
                    .child(
                        div()
                            .id("insp-quick-open")
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(5.))
                            .px(px(9.))
                            .py(px(5.))
                            .rounded(px(8.))
                            .border_1()
                            .border_color(if quick_open {
                                theme::mode_focus_border(plan)
                            } else {
                                theme::border()
                            })
                            .bg(if quick_open {
                                theme::mode_selected_row(plan)
                            } else {
                                theme::code_bg()
                            })
                            .text_size(px(12.))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .whitespace_nowrap()
                            .text_color(if quick_open {
                                theme::mode_accent(plan)
                            } else {
                                theme::text_muted()
                            })
                            .cursor_pointer()
                            .hover(|s| s.bg(theme::card_hover()).text_color(theme::text()))
                            .on_click(cx.listener(
                                |this: &mut AppView, _: &ClickEvent, window, cx| {
                                    this.toggle_inspector_quick_open(window, cx);
                                    cx.notify();
                                },
                            ))
                            .child(icons::icon(
                                IconName::Search,
                                12.0,
                                if quick_open {
                                    theme::mode_accent(plan)
                                } else {
                                    theme::text_muted()
                                },
                            ))
                            .child("Abrir ruta…"),
                    )
                    .child(
                        div()
                            .id("inspector-close")
                            .flex()
                            .flex_none()
                            .items_center()
                            .justify_center()
                            .w(px(26.))
                            .h(px(26.))
                            .rounded(px(8.))
                            .cursor_pointer()
                            .hover(|s| s.bg(theme::card_hover()))
                            .on_click(cx.listener(
                                |this: &mut AppView, _: &ClickEvent, _window, cx| {
                                    this.toggle_inspector();
                                    cx.notify();
                                },
                            ))
                            .child(icons::icon(IconName::Close, 14.0, theme::text_muted())),
                    ),
            ),
    );

    // ----- Pestañas -----
    let mut tabs = div()
        .id("inspector-tabs")
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.))
        .w_full()
        .px(px(10.))
        .py(px(6.))
        .bg(rgba(0xFFFFFF03))
        .border_b_1()
        .border_color(theme::border())
        .overflow_x_scroll();
    if state.inspector_tabs.is_empty() {
        tabs = tabs.child(
            div()
                .px(px(4.))
                .py(px(3.))
                .text_size(px(11.5))
                .text_color(theme::text_faint())
                .whitespace_nowrap()
                .child("Sin pestañas abiertas"),
        );
    }
    for (idx, tab) in state.inspector_tabs.iter().enumerate() {
        let active = idx == state.inspector_active;
        let title = tab.title();
        let has_diff = tab.diff.is_some();
        tabs = tabs.child(
            div()
                .id(SharedString::from(format!("inspector-tab-{}", idx)))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .h(px(28.))
                .px(px(9.))
                .rounded(px(7.))
                .flex_none()
                .border_1()
                .border_color(if active {
                    theme::mode_focus_border(plan)
                } else {
                    theme::border()
                })
                .bg(if active {
                    theme::mode_selected_row(plan)
                } else {
                    theme::code_bg()
                })
                .cursor_pointer()
                .hover(|s| s.bg(theme::card_hover()))
                .on_click(
                    cx.listener(move |this: &mut AppView, _: &ClickEvent, _window, cx| {
                        this.activate_inspector_tab(idx);
                        cx.notify();
                    }),
                )
                .child(
                    div()
                        .w(px(2.))
                        .h(px(14.))
                        .flex_none()
                        .rounded(px(1.))
                        .bg(if active {
                            theme::mode_accent(plan)
                        } else {
                            rgba(0x00000000)
                        }),
                )
                .child(icons::icon(
                    IconName::File,
                    12.0,
                    if active {
                        theme::mode_accent(plan)
                    } else {
                        theme::text_dim()
                    },
                ))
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
                        .child(truncate_chars(&title, 20)),
                )
                .when(has_diff, |el| {
                    el.child(icons::icon(IconName::Diff, 12.0, theme::success()))
                })
                .child(
                    div()
                        .id(SharedString::from(format!("inspector-tab-close-{}", idx)))
                        .flex()
                        .flex_none()
                        .items_center()
                        .justify_center()
                        .w(px(18.))
                        .h(px(18.))
                        .rounded(px(5.))
                        .cursor_pointer()
                        .occlude()
                        .hover(|s| s.bg(theme::hover_row()))
                        .on_click(cx.listener(
                            move |this: &mut AppView, _: &ClickEvent, _window, cx| {
                                cx.stop_propagation();
                                this.close_inspector_tab(idx);
                                cx.notify();
                            },
                        ))
                        .child(icons::icon(
                            IconName::Close,
                            11.0,
                            if active {
                                theme::text_muted()
                            } else {
                                theme::text_dim()
                            },
                        )),
                ),
        );
    }
    panel = panel.child(tabs);

    // ----- Quick-open de ruta (panel bajo las pestañas, también sin pestañas) -----
    if state.inspector_quick_open {
        let active_idx = state.inspector_quick_index;
        let mut quick = div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(6.))
            .px(px(12.))
            .py(px(10.))
            .bg(rgba(0xFFFFFF05))
            .border_b_1()
            .border_color(theme::border());

        let search_well = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(7.))
            .w_full()
            .min_w_0()
            .px(px(10.))
            .py(px(6.))
            .rounded(px(9.))
            .bg(theme::code_bg())
            .border_1()
            .border_color(theme::mode_focus_border(plan))
            .child(icons::icon(IconName::Search, 13.0, theme::text_faint()))
            .child(
                div().flex_1().min_w_0().child(
                    Input::new(&view.inspector_quick_input)
                        .appearance(false)
                        .bordered(false)
                        .w_full(),
                ),
            )
            .child(
                div()
                    .id("insp-quick-close")
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .w(px(20.))
                    .h(px(20.))
                    .rounded(px(5.))
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::hover_row()))
                    .on_click(
                        cx.listener(|this: &mut AppView, _: &ClickEvent, _window, cx| {
                            this.close_inspector_quick_open(cx);
                            cx.notify();
                        }),
                    )
                    .child(icons::icon(IconName::Close, 12.0, theme::text_dim())),
            );
        quick = quick.child(search_well);

        if state.inspector_quick_loading {
            quick = quick.child(
                div()
                    .px(px(6.))
                    .py(px(3.))
                    .text_size(px(11.5))
                    .text_color(theme::text_faint())
                    .child("Buscando…"),
            );
        } else if state.inspector_quick_results.is_empty() {
            quick = quick.child(
                div()
                    .px(px(6.))
                    .py(px(3.))
                    .text_size(px(11.5))
                    .text_color(theme::text_faint())
                    .child("Sin coincidencias en el workspace"),
            );
        } else {
            let mut results = div()
                .id("insp-quick-results")
                .flex()
                .flex_col()
                .gap(px(2.))
                .w_full()
                .min_w_0()
                .max_h(px(200.))
                .overflow_y_scroll();
            for (i, path) in state.inspector_quick_results.iter().enumerate() {
                let selected = i == active_idx;
                results = results.child(
                    div()
                        .id(SharedString::from(format!("insp-quick-{i}")))
                        .flex()
                        .flex_none()
                        .flex_row()
                        .items_center()
                        .gap(px(7.))
                        .w_full()
                        .min_w_0()
                        .h(px(26.))
                        .px(px(8.))
                        .rounded(px(6.))
                        .when(selected, |el| el.bg(theme::selected_row()))
                        .cursor_pointer()
                        .hover(|s| s.bg(theme::hover_row()))
                        .on_click(cx.listener(
                            move |this: &mut AppView, _: &ClickEvent, window, cx| {
                                this.open_inspector_quick_index(i, window, cx);
                                cx.notify();
                            },
                        ))
                        .child(icons::icon(
                            IconName::File,
                            12.0,
                            if selected {
                                theme::accent()
                            } else {
                                theme::text_dim()
                            },
                        ))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .font_family(MONO_FONT)
                                .text_size(px(12.))
                                .text_color(if selected {
                                    theme::text()
                                } else {
                                    theme::text_muted()
                                })
                                .whitespace_nowrap()
                                .overflow_hidden()
                                .text_ellipsis()
                                .child(truncate_chars(path, 64)),
                        ),
                );
            }
            quick = quick.child(results);
        }
        panel = panel.child(quick);
    }

    // ----- Cuerpo -----
    let Some(tab) = state.inspector_tabs.get(state.inspector_active).cloned() else {
        panel = panel.child(
            div()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(10.))
                .p(px(24.))
                .child(crate::ui::fox_logo::render(44.0))
                .child(
                    div()
                        .text_size(px(13.))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme::text())
                        .child("Inspector listo"),
                )
                .child(
                    div()
                        .max_w(px(320.))
                        .text_size(px(12.))
                        .line_height(px(18.))
                        .text_color(theme::text_faint())
                        .text_center()
                        .whitespace_normal()
                        .child(
                            "Haz clic en cualquier ruta de archivo del chat o en «Abrir» de una tarjeta de herramienta para ver su contenido y su diff.",
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .pt(px(2.))
                        .child(crate::ui::key_chip("Ctrl+E"))
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(theme::text_dim())
                                .child("mostrar / ocultar el Inspector"),
                        ),
                ),
        );
        return panel.into_any_element();
    };

    let active_idx = state.inspector_active;
    let has_diff = tab.diff.is_some();

    // Fila A: ruta del archivo + recargar.
    panel = panel.child(
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.))
            .w_full()
            .min_w_0()
            .px(px(12.))
            .pt(px(8.))
            .pb(px(4.))
            .child(icons::icon(IconName::File, 13.0, theme::text_faint()))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .font_family(MONO_FONT)
                    .text_size(px(12.))
                    .text_color(theme::text_muted())
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .text_ellipsis()
                    .child(tab.path.clone()),
            )
            .child(
                div()
                    .id("insp-reload")
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .w(px(26.))
                    .h(px(26.))
                    .rounded(px(7.))
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::card_hover()))
                    .on_click(cx.listener(
                        move |this: &mut AppView, _: &ClickEvent, _window, cx| {
                            this.reload_inspector_tab(active_idx, cx);
                            cx.notify();
                        },
                    ))
                    .child(icons::icon(IconName::Refresh, 13.0, theme::text_muted())),
            ),
    );

    // Fila B: controles de vista + revertir archivo.
    let mut left_controls = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(6.))
        .flex_1()
        .min_w_0();
    if has_diff {
        left_controls = left_controls.child(segmented_group(vec![
            toggle_chip(
                "insp-code",
                "Código",
                !tab.show_diff,
                plan,
                cx,
                |this, cx| {
                    this.set_inspector_view(false);
                    cx.notify();
                },
            )
            .into_any_element(),
            toggle_chip("insp-diff", "Diff", tab.show_diff, plan, cx, |this, cx| {
                this.set_inspector_view(true);
                cx.notify();
            })
            .into_any_element(),
        ]));
        if tab.show_diff {
            left_controls = left_controls.child(segmented_group(vec![
                toggle_chip(
                    "insp-unified",
                    "Unificado",
                    !tab.split,
                    plan,
                    cx,
                    |this, cx| {
                        this.set_inspector_split(false);
                        cx.notify();
                    },
                )
                .into_any_element(),
                toggle_chip(
                    "insp-split",
                    "Lado a lado",
                    tab.split,
                    plan,
                    cx,
                    |this, cx| {
                        this.set_inspector_split(true);
                        cx.notify();
                    },
                )
                .into_any_element(),
            ]));
        }
    }
    let mut actions = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(8.))
        .w_full()
        .px(px(12.))
        .pt(px(4.))
        .pb(px(8.))
        .border_b_1()
        .border_color(theme::border())
        .child(left_controls);
    if has_diff {
        actions = actions.child(
            div()
                .id("insp-revert-file")
                .flex()
                .flex_none()
                .flex_row()
                .items_center()
                .gap(px(5.))
                .px(px(9.))
                .py(px(5.))
                .rounded(px(7.))
                .border_1()
                .border_color(rgba(0xFFB86B59))
                .bg(theme::approval_bg())
                .text_size(px(11.5))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(theme::warning())
                .whitespace_nowrap()
                .cursor_pointer()
                .hover(|s| {
                    s.bg(rgba(0xFFB86B2E))
                        .border_color(rgba(0xFFB86BB0))
                        .text_color(theme::text())
                })
                .on_click(
                    cx.listener(move |this: &mut AppView, _: &ClickEvent, _window, cx| {
                        this.revert_inspector_file(active_idx, cx);
                        cx.notify();
                    }),
                )
                .child(icons::icon(IconName::Rewind, 12.0, theme::warning()))
                .child("Revertir archivo"),
        );
    }
    panel = panel.child(actions);

    let body: AnyElement = if tab.show_diff {
        if let Some(diff) = &tab.diff {
            let header = div()
                .flex()
                .flex_row()
                .flex_none()
                .items_center()
                .gap(px(6.))
                .w_full()
                .px(px(12.))
                .py(px(6.))
                .border_b_1()
                .border_color(theme::border())
                .child(
                    div()
                        .flex_none()
                        .px(px(6.))
                        .py(px(1.))
                        .rounded(px(5.))
                        .bg(theme::success_bg())
                        .font_family(MONO_FONT)
                        .text_size(px(11.))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme::success())
                        .whitespace_nowrap()
                        .child(format!("+{}", diff.added)),
                )
                .child(
                    div()
                        .flex_none()
                        .px(px(6.))
                        .py(px(1.))
                        .rounded(px(5.))
                        .bg(theme::danger_bg())
                        .font_family(MONO_FONT)
                        .text_size(px(11.))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme::danger())
                        .whitespace_nowrap()
                        .child(format!("-{}", diff.removed)),
                )
                .child(
                    div()
                        .ml(px(2.))
                        .text_size(px(11.))
                        .text_color(theme::text_faint())
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .text_ellipsis()
                        .child(if tab.split {
                            "Diff lado a lado"
                        } else {
                            "Diff unificado"
                        }),
                );
            let ops = diff_lines(&diff.before, &diff.after);
            let truncated = ops.len() > MAX_DIFF_LINES;
            let ops: Vec<DiffOp> = ops.into_iter().take(MAX_DIFF_LINES).collect();
            let view_el = if tab.split {
                render_split(&ops, truncated)
            } else {
                render_unified(&ops, truncated)
            };
            div()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .w_full()
                .flex()
                .flex_col()
                .child(header)
                .child(view_el)
                .into_any_element()
        } else {
            render_code(tab.content.as_deref().unwrap_or(""), tab.truncated)
        }
    } else {
        render_code(tab.content.as_deref().unwrap_or(""), tab.truncated)
    };
    panel.child(body).into_any_element()
}

fn segmented_group(children: Vec<AnyElement>) -> impl IntoElement {
    let mut group = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(2.))
        .p(px(2.))
        .rounded(px(8.))
        .flex_none()
        .bg(theme::code_bg())
        .border_1()
        .border_color(theme::border());
    for child in children {
        group = group.child(child);
    }
    group
}

fn toggle_chip(
    id: &'static str,
    label: &'static str,
    active: bool,
    plan: bool,
    cx: &mut Context<AppView>,
    on_click: fn(&mut AppView, &mut Context<AppView>),
) -> impl IntoElement {
    div()
        .id(id)
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .h(px(26.))
        .px(px(10.))
        .rounded(px(6.))
        .border_1()
        .border_color(if active {
            theme::mode_focus_border(plan)
        } else {
            rgba(0x00000000)
        })
        .bg(if active {
            theme::mode_selected_row(plan)
        } else {
            rgba(0x00000000)
        })
        .text_size(px(11.5))
        .font_weight(if active {
            gpui::FontWeight::SEMIBOLD
        } else {
            gpui::FontWeight::MEDIUM
        })
        .text_color(if active {
            theme::mode_accent(plan)
        } else {
            theme::text_muted()
        })
        .whitespace_nowrap()
        .cursor_pointer()
        .hover(|s| s.bg(theme::card_hover()).text_color(theme::text()))
        .on_click(
            cx.listener(move |this: &mut AppView, _: &ClickEvent, _window, cx| {
                on_click(this, cx);
            }),
        )
        .child(label)
}

fn render_code(content: &str, truncated: bool) -> AnyElement {
    let lines: Vec<&str> = content.lines().collect();
    let total = lines.len();
    let shown = total.min(MAX_CODE_LINES);
    let mut col = div()
        .id("inspector-code-scroll")
        .flex_1()
        .min_h_0()
        .min_w_0()
        .w_full()
        .overflow_y_scroll()
        .overflow_x_scroll()
        .flex()
        .flex_col()
        .items_start()
        .py(px(8.))
        .font_family(MONO_FONT)
        .text_size(px(12.5))
        .line_height(px(19.));
    if total == 0 {
        col = col.child(
            div()
                .px(px(12.))
                .py(px(4.))
                .text_size(px(12.))
                .text_color(theme::text_faint())
                .child("(archivo vacío)"),
        );
    }
    for (idx, line) in lines.iter().take(shown).enumerate() {
        let n = idx + 1;
        let code = if line.is_empty() {
            " ".to_string()
        } else {
            line.replace('\t', "    ")
        };
        col = col.child(
            div()
                .flex()
                .flex_row()
                .items_stretch()
                .flex_none()
                .min_h(px(20.))
                .child(
                    div()
                        .w(px(44.))
                        .flex_none()
                        .flex()
                        .justify_end()
                        .items_center()
                        .pr(px(10.))
                        .border_r_1()
                        .border_color(rgba(0xFFFFFF0F))
                        .text_size(px(11.5))
                        .text_color(theme::text_dim())
                        .child(format!("{n}")),
                )
                .child(
                    div()
                        .flex_none()
                        .pl(px(10.))
                        .pr(px(16.))
                        .py(px(1.))
                        .whitespace_nowrap()
                        .text_color(theme::text())
                        .child(code),
                ),
        );
    }
    if total > shown || truncated {
        col = col.child(
            div()
                .flex_none()
                .px(px(12.))
                .py(px(8.))
                .text_size(px(11.5))
                .line_height(px(16.))
                .text_color(theme::text_faint())
                .child(format!(
                    "… vista truncada: {shown} de {total} líneas{}",
                    if truncated {
                        " (archivo recortado)"
                    } else {
                        ""
                    }
                )),
        );
    }
    col.into_any_element()
}

fn diff_gutter(label: String, border_right: bool) -> Div {
    let mut cell = div()
        .w(px(38.))
        .flex_none()
        .flex()
        .justify_end()
        .items_center()
        .pr(px(6.))
        .py(px(1.))
        .font_family(MONO_FONT)
        .text_size(px(11.))
        .text_color(theme::text_dim())
        .child(label);
    if border_right {
        cell = cell.border_r_1().border_color(rgba(0xFFFFFF0F));
    }
    cell
}

fn render_unified(ops: &[DiffOp], truncated: bool) -> AnyElement {
    let mut col = div()
        .id("inspector-diff-unified")
        .flex_1()
        .min_h_0()
        .min_w_0()
        .w_full()
        .overflow_y_scroll()
        .overflow_x_scroll()
        .flex()
        .flex_col()
        .items_start()
        .font_family(MONO_FONT)
        .text_size(px(12.5))
        .line_height(px(19.));
    let mut old_no = 1usize;
    let mut new_no = 1usize;
    for op in ops {
        let (old_label, new_label, marker, marker_color, row_bg, code_color, edge) = match op {
            DiffOp::Equal(_) => {
                let o = format!("{old_no}");
                let n = format!("{new_no}");
                old_no += 1;
                new_no += 1;
                (
                    o,
                    n,
                    " ",
                    theme::text_dim(),
                    rgba(0x00000000),
                    theme::diff_context_text(),
                    rgba(0x00000000),
                )
            }
            DiffOp::Delete(_) => {
                let o = format!("{old_no}");
                old_no += 1;
                (
                    o,
                    String::new(),
                    "-",
                    theme::danger(),
                    theme::danger_bg(),
                    theme::diff_removed_text(),
                    theme::danger(),
                )
            }
            DiffOp::Insert(_) => {
                let n = format!("{new_no}");
                new_no += 1;
                (
                    String::new(),
                    n,
                    "+",
                    theme::success(),
                    theme::success_bg(),
                    theme::diff_added_text(),
                    theme::success(),
                )
            }
        };
        let text = match op {
            DiffOp::Equal(t) | DiffOp::Delete(t) | DiffOp::Insert(t) => t.as_str(),
        };
        let code = if text.is_empty() {
            " ".to_string()
        } else {
            text.replace('\t', "    ")
        };
        col = col.child(
            div()
                .flex()
                .flex_row()
                .items_stretch()
                .flex_none()
                .min_w_full()
                .min_h(px(20.))
                .bg(row_bg)
                .border_l_2()
                .border_color(edge)
                .child(diff_gutter(old_label, false))
                .child(diff_gutter(new_label, true))
                .child(
                    div()
                        .w(px(16.))
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(12.))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(marker_color)
                        .child(marker),
                )
                .child(
                    div()
                        .flex_none()
                        .pl(px(10.))
                        .pr(px(16.))
                        .py(px(1.))
                        .whitespace_nowrap()
                        .text_color(code_color)
                        .child(code),
                ),
        );
    }
    if truncated {
        col = col.child(
            div()
                .flex_none()
                .min_w_full()
                .px(px(12.))
                .py(px(8.))
                .text_size(px(11.5))
                .line_height(px(16.))
                .text_color(theme::text_faint())
                .child("… diff truncado para mantener 120 FPS"),
        );
    }
    col.into_any_element()
}

fn split_side(text: &str, color: Rgba, bg: Rgba, edge: Rgba) -> Div {
    let content = if text.is_empty() {
        " ".to_string()
    } else {
        text.replace('\t', "    ")
    };
    div()
        .flex_1()
        .min_w_0()
        .px(px(10.))
        .py(px(1.))
        .bg(bg)
        .border_l_2()
        .border_color(edge)
        .text_color(color)
        .whitespace_normal()
        .child(content)
}

fn split_empty(bg: Rgba, edge: Rgba) -> Div {
    div()
        .flex_1()
        .min_w_0()
        .px(px(10.))
        .py(px(1.))
        .bg(bg)
        .border_l_2()
        .border_color(edge)
}

fn split_header_cell(label: &'static str) -> Div {
    div()
        .flex_1()
        .min_w_0()
        .px(px(10.))
        .py(px(5.))
        .bg(rgba(0xFFFFFF0A))
        .border_l_2()
        .border_color(rgba(0x00000000))
        .text_size(px(10.5))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(theme::text_faint())
        .whitespace_nowrap()
        .child(label)
}

fn render_split(ops: &[DiffOp], truncated: bool) -> AnyElement {
    let mut col = div()
        .id("inspector-diff-split")
        .flex_1()
        .min_h_0()
        .min_w_0()
        .w_full()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .font_family(MONO_FONT)
        .text_size(px(12.))
        .line_height(px(18.));
    col = col.child(
        div()
            .flex()
            .flex_row()
            .items_stretch()
            .w_full()
            .flex_none()
            .border_b_1()
            .border_color(theme::border())
            .child(split_header_cell("Antes"))
            .child(div().w(px(1.)).flex_none().bg(theme::border()))
            .child(split_header_cell("Después")),
    );
    for op in ops {
        let transparent = rgba(0x00000000);
        let (left, right) = match op {
            DiffOp::Equal(t) => (
                split_side(t, theme::diff_context_text(), rgba(0xFFFFFF04), transparent),
                split_side(t, theme::diff_context_text(), rgba(0xFFFFFF04), transparent),
            ),
            DiffOp::Delete(t) => (
                split_side(
                    t,
                    theme::diff_removed_text(),
                    theme::danger_bg(),
                    theme::danger(),
                ),
                split_empty(rgba(0xFF5C7A0F), transparent),
            ),
            DiffOp::Insert(t) => (
                split_empty(rgba(0x34D3990F), transparent),
                split_side(
                    t,
                    theme::diff_added_text(),
                    theme::success_bg(),
                    theme::success(),
                ),
            ),
        };
        col = col.child(
            div()
                .flex()
                .flex_row()
                .items_stretch()
                .w_full()
                .flex_none()
                .min_h(px(20.))
                .child(left)
                .child(div().w(px(1.)).flex_none().bg(theme::border()))
                .child(right),
        );
    }
    if truncated {
        col = col.child(
            div()
                .w_full()
                .flex_none()
                .px(px(12.))
                .py(px(8.))
                .text_size(px(11.5))
                .line_height(px(16.))
                .text_color(theme::text_faint())
                .child("… diff truncado para mantener 120 FPS"),
        );
    }
    col.into_any_element()
}
