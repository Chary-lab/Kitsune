//! Pantalla inicial ultra-minimalista estilo OpenCode Desktop con cristal ahumado:
//! mascota Kitsune + wordmark tipográfico `kitsune`, Composer Glass (752px,
//! alineado con la columna del chat), fila de metadatos (workspace + rama Git +
//! ruta + estado Blood) y aviso reciente.

use gpui::{
    AnyElement, ClickEvent, Context, IntoElement, ParentElement, SharedString, Styled, div,
    prelude::*, px, rgba,
};
use gpui_component::input::Input;

use crate::app::AppView;
use crate::state::UiMessage;
use crate::theme;
use crate::ui::icons::{self, IconName};
use crate::ui::{composer, truncate_chars};

/// ¿El binario nativo `blood` está disponible según el resumen del arranque?
pub fn blood_ready(summary: &str) -> bool {
    summary
        .split('·')
        .map(str::trim)
        .find(|part| part.to_ascii_lowercase().starts_with("blood "))
        .map(|part| part.contains('✓'))
        .unwrap_or(false)
}

pub fn render(view: &AppView, cx: &mut Context<AppView>) -> AnyElement {
    let state = &view.state;
    let workspace = view.workspace_text.clone();
    let folder = state
        .workspace
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| workspace.clone());
    let branch = state
        .git_branch
        .clone()
        .unwrap_or_else(|| "sin git".to_string());
    let ready = blood_ready(&state.blood_summary);
    let accent = theme::mode_accent(state.agent_mode.is_plan());

    let mut column = div()
        .w_full()
        .max_w(theme::COMPOSER_MAX_WIDTH)
        .mx_auto()
        .flex()
        .flex_col()
        .gap(px(18.));

    // ---------- Wordmark tipográfico + emblema line-art ----------
    column = column.child(
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_center()
            .gap(px(12.))
            .pb(px(4.))
            .child(crate::ui::fox_logo::render(40.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_baseline()
                    .text_size(px(34.))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(div().text_color(theme::text_faint()).child("kits"))
                    .child(div().text_color(theme::text()).child("une")),
            ),
    );

    // ---------- Composer Glass ----------
    column = column.child(composer::render(view, cx));

    // ---------- Sugerencias rápidas de arranque ----------
    if !state.busy {
        let suggestions: [(&str, &str, IconName); 3] = [
            (
                "Explorar el repositorio",
                "Mapea la arquitectura del repositorio con blood_map y resume módulos, símbolos y puntos clave.",
                IconName::Layers,
            ),
            (
                "Verificar el proyecto",
                "Ejecuta blood_verify para verificar el proyecto (build/tests) y explícame el resultado y cómo corregir cualquier fallo.",
                IconName::ShieldCheck,
            ),
            (
                "¿Qué puedes hacer?",
                "Explícame brevemente qué puedes hacer en este workspace, qué herramientas Blood tienes disponibles y cómo trabajar contigo.",
                IconName::Info,
            ),
        ];
        let mut quick = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .justify_center()
            .gap(px(8.))
            .w_full();
        for (idx, (label, prompt, icon)) in suggestions.into_iter().enumerate() {
            quick = quick.child(
                div()
                    .id(SharedString::from(format!("welcome-quick-{idx}")))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.))
                    .px(px(10.))
                    .py(px(6.))
                    .rounded(px(9.))
                    .bg(gpui::rgba(0xFFFFFF07))
                    .border_1()
                    .border_color(theme::border())
                    .text_size(px(12.))
                    .text_color(theme::text_muted())
                    .cursor_pointer()
                    .hover(|s| {
                        s.bg(theme::hover_row())
                            .border_color(theme::border_strong())
                            .text_color(theme::text())
                    })
                    .on_click(
                        cx.listener(move |this: &mut AppView, _: &ClickEvent, window, cx| {
                            this.apply_quick_action(prompt, window, cx);
                        }),
                    )
                    .child(icons::icon(icon, 13.0, accent))
                    .child(label),
            );
        }
        column = column.child(quick);
    }

    // ---------- Fila de metadatos bajo el composer ----------
    let name_button = div()
        .id("welcome-workspace-selector")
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
            cx.listener(|this: &mut AppView, _: &ClickEvent, window, cx| {
                this.toggle_workspace_editor(window, cx);
            }),
        )
        .child(icons::icon(IconName::Folder, 12.0, theme::text_faint()))
        .child(
            div()
                .min_w_0()
                .text_size(px(12.))
                .text_color(theme::text_muted())
                .whitespace_nowrap()
                .overflow_hidden()
                .text_ellipsis()
                .child(truncate_chars(&folder, 32)),
        )
        .child(icons::icon(
            if state.workspace_editor_open {
                IconName::ChevronDown
            } else {
                IconName::ChevronRight
            },
            11.0,
            theme::text_dim(),
        ));

    let branch_chip = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(5.))
        .min_w_0()
        .px(px(6.))
        .py(px(3.))
        .child(icons::icon(IconName::GitBranch, 12.0, theme::text_faint()))
        .child(
            div()
                .min_w_0()
                .text_size(px(12.))
                .text_color(theme::text_faint())
                .whitespace_nowrap()
                .overflow_hidden()
                .text_ellipsis()
                .child(truncate_chars(&branch, 28)),
        );

    let (blood_label, blood_color) = if ready {
        ("blood ready", theme::success())
    } else {
        ("blood · fallback Rust", theme::text_faint())
    };

    let left_meta = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.))
        .min_w_0()
        .flex_1()
        .child(name_button)
        .child(branch_chip);

    let right_meta = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(10.))
        .min_w_0()
        .justify_end()
        .child(
            div()
                .min_w_0()
                .text_size(px(12.))
                .text_color(theme::text_faint())
                .whitespace_nowrap()
                .overflow_hidden()
                .text_ellipsis()
                .child(truncate_chars(&workspace, 48)),
        )
        .child(
            div()
                .flex_none()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(5.))
                .child(div().w(px(5.)).h(px(5.)).rounded(px(999.)).bg(blood_color))
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(if ready {
                            theme::text_muted()
                        } else {
                            theme::text_faint()
                        })
                        .child(blood_label),
                ),
        );

    column = column.child(
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(16.))
            .w_full()
            .px(px(4.))
            .child(left_meta)
            .child(right_meta),
    );

    // ---------- Editor de workspace (glass, solo al pulsar el selector) ----------
    if state.workspace_editor_open {
        column = column.child(
            div()
                .relative()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(8.))
                .p(px(12.))
                .rounded(theme::RADIUS_CARD)
                .bg(theme::card())
                .border_1()
                .border_color(theme::border_strong())
                .shadow(theme::card_shadow())
                .overflow_hidden()
                .child(crate::ui::specular_highlight())
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .px(px(10.))
                                .py(px(6.))
                                .rounded(px(9.))
                                .bg(theme::code_bg())
                                .child(
                                    Input::new(&view.workspace_input)
                                        .appearance(false)
                                        .bordered(false)
                                        .w_full(),
                                ),
                        )
                        .child(
                            div()
                                .id("welcome-open-workspace")
                                .flex_none()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(5.))
                                .px(px(10.))
                                .py(px(6.))
                                .rounded(px(9.))
                                .text_size(px(12.))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(accent)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme::hover_row()))
                                .on_click(cx.listener(
                                    |this: &mut AppView, _: &ClickEvent, window, cx| {
                                        this.apply_workspace(window, cx);
                                    },
                                ))
                                .child(icons::icon(IconName::Folder, 12.0, accent))
                                .child("Abrir"),
                        )
                        .child(
                            div()
                                .id("welcome-browse-workspace")
                                .flex_none()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(5.))
                                .px(px(10.))
                                .py(px(6.))
                                .rounded(px(9.))
                                .text_size(px(12.))
                                .text_color(theme::text_muted())
                                .cursor_pointer()
                                .whitespace_nowrap()
                                .hover(|s| s.bg(theme::hover_row()).text_color(theme::text()))
                                .on_click(cx.listener(
                                    |this: &mut AppView, _: &ClickEvent, window, cx| {
                                        this.browse_workspace(window, cx);
                                        cx.notify();
                                    },
                                ))
                                .child(icons::icon(IconName::Folder, 12.0, theme::text_muted()))
                                .child("Elegir carpeta…"),
                        )
                        .child(
                            div()
                                .id("welcome-cwd")
                                .flex_none()
                                .px(px(10.))
                                .py(px(6.))
                                .rounded(px(9.))
                                .text_size(px(12.))
                                .text_color(theme::text_muted())
                                .cursor_pointer()
                                .hover(|s| s.bg(theme::hover_row()).text_color(theme::text()))
                                .on_click(cx.listener(
                                    |this: &mut AppView, _: &ClickEvent, window, cx| {
                                        this.use_current_dir_workspace(window, cx);
                                    },
                                ))
                                .child("Usar cwd"),
                        ),
                )
                .child(
                    div()
                        .px(px(4.))
                        .min_w_0()
                        .text_size(px(11.5))
                        .text_color(theme::text_faint())
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .text_ellipsis()
                        .child(format!(
                            "Ruta actual: {} · Enter para aplicar",
                            truncate_chars(&workspace, 96)
                        )),
                ),
        );
    }

    // ---------- Aviso más reciente (si existe) ----------
    if let Some((text, is_error)) = state.messages.iter().rev().find_map(|m| match m {
        UiMessage::Notice { text, is_error, .. } => Some((text.clone(), *is_error)),
        _ => None,
    }) {
        column = column.child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_start()
                .gap(px(8.))
                .px(px(12.))
                .py(px(8.))
                .rounded(px(10.))
                .overflow_hidden()
                .bg(if is_error {
                    theme::danger_bg()
                } else {
                    theme::hover_row()
                })
                .text_size(px(12.))
                .text_color(if is_error {
                    theme::danger()
                } else {
                    theme::text_faint()
                })
                .child(icons::icon(
                    if is_error {
                        IconName::Warning
                    } else {
                        IconName::Info
                    },
                    13.0,
                    if is_error {
                        theme::danger()
                    } else {
                        theme::text_dim()
                    },
                ))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .max_h(px(54.))
                        .overflow_hidden()
                        .whitespace_normal()
                        .line_clamp(3)
                        .child(truncate_chars(&text, 600)),
                ),
        );
    }

    // ---------- Fondo: lienzo ahumado con halos muy tenues ----------
    div()
        .size_full()
        .relative()
        .overflow_hidden()
        .child(
            div()
                .absolute()
                .top(px(-220.))
                .left(px(-140.))
                .w(px(520.))
                .h(px(520.))
                .rounded(px(999.))
                .bg(rgba(0xFF365E0B)),
        )
        .child(
            div()
                .absolute()
                .bottom(px(-240.))
                .right(px(-120.))
                .w(px(540.))
                .h(px(540.))
                .rounded(px(999.))
                .bg(rgba(0x8B93FF0A)),
        )
        .child(
            div()
                .id("onboarding-scroll")
                .size_full()
                .flex()
                .flex_col()
                .overflow_y_scroll()
                .child(
                    div()
                        .w_full()
                        .min_h(px(560.))
                        .flex_1()
                        .flex()
                        .flex_col()
                        .justify_center()
                        .px(px(24.))
                        .py(px(32.))
                        .child(column),
                ),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detecta_blood_ready() {
        assert!(blood_ready(
            "bgrep ✓ Blood · bfd ✓ Blood · bjq ✓ Blood · blood ✓ Blood"
        ));
        assert!(!blood_ready(
            "bgrep ✓ Blood · bfd ✓ Blood · bjq ✓ Blood · blood no detectado"
        ));
        assert!(!blood_ready(""));
    }
}
