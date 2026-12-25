pub mod blood_tool_card;
pub mod command_palette;
pub mod composer;
pub mod context_panel;
pub mod fox_logo;
pub mod icons;
pub mod inspector_panel;
pub mod message_list;
pub mod onboarding;
pub mod settings_view;
pub mod sidebar;
pub mod telemetry_hud;
pub mod workspace_picker;

use gpui::{AnyElement, Div, IntoElement, ParentElement, Styled, div, px};

use crate::theme;
use crate::ui::icons::IconName;

/// Modal flotante glass (paleta Ctrl+P, menú ≡, popovers): cristal más denso,
/// sombra profunda y borde elevado.
pub fn glass_modal() -> Div {
    div()
        .bg(theme::modal())
        .border_1()
        .border_color(theme::border_strong())
        .rounded(theme::RADIUS_CARD)
        .shadow(theme::modal_shadow())
}

/// Campo de entrada tipo well (Input de `gpui-component` sin borde propio ni
/// borde exterior: solo superficie `code_bg` + radio para evitar cajas anidadas).
pub fn input_well(input: &gpui::Entity<gpui_component::input::InputState>) -> Div {
    div()
        .w_full()
        .px(px(10.))
        .py(px(5.))
        .bg(theme::code_bg())
        .rounded(px(9.))
        .child(
            gpui_component::input::Input::new(input)
                .appearance(false)
                .bordered(false)
                .w_full(),
        )
}

/// Línea especular de 1px en el borde superior de una superficie glass.
pub fn specular_highlight() -> AnyElement {
    div()
        .absolute()
        .top_0()
        .left(px(14.))
        .right(px(14.))
        .h(px(1.))
        .bg(theme::specular())
        .into_any_element()
}

/// Chip de atajo de teclado (texto tenue monoespaciado, nunca se parte).
pub fn key_chip(label: impl Into<String>) -> AnyElement {
    div()
        .flex_none()
        .px(px(6.))
        .py(px(2.))
        .rounded(px(5.))
        .bg(gpui::rgba(0xFFFFFF0A))
        .border_1()
        .border_color(gpui::rgba(0xFFFFFF0F))
        .text_size(px(10.5))
        .font_family("Consolas")
        .text_color(theme::text_faint())
        .whitespace_nowrap()
        .child(label.into())
        .into_any_element()
}

/// Fila de ajuste con icono, título, descripción y control a la derecha.
#[allow(clippy::too_many_arguments)]
pub fn setting_row(
    icon: IconName,
    title: impl Into<String>,
    desc: impl Into<String>,
    control: AnyElement,
) -> AnyElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_4()
        .w_full()
        .px(px(16.))
        .py(px(12.))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_3()
                .flex_1()
                .min_w_0()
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
                        .child(icons::icon(icon, 14.0, theme::text_muted())),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .min_w_0()
                        .child(
                            div()
                                .text_size(px(13.))
                                .text_color(theme::text())
                                .whitespace_nowrap()
                                .overflow_hidden()
                                .text_ellipsis()
                                .child(title.into()),
                        )
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(theme::text_faint())
                                .whitespace_normal()
                                .child(desc.into()),
                        ),
                ),
        )
        .child(div().flex_none().flex().items_center().child(control))
        .into_any_element()
}

/// Divisor horizontal de 1px entre filas de una tarjeta glass.
pub fn row_divider() -> AnyElement {
    div()
        .w_full()
        .h(px(1.))
        .bg(gpui::rgba(0xFFFFFF0A))
        .into_any_element()
}

pub fn format_duration(micros: u64) -> String {
    if micros < 1_000 {
        format!("{micros} µs")
    } else if micros < 1_000_000 {
        format!("{:.1} ms", micros as f64 / 1_000.0)
    } else {
        format!("{:.2} s", micros as f64 / 1_000_000.0)
    }
}

pub fn format_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.2}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 10_000 {
        format!("{:.0}k", tokens as f64 / 1_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}k", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}

pub fn format_bytes(bytes: usize) -> String {
    if bytes >= 1_048_576 {
        format!("{:.1} MB", bytes as f64 / 1_048_576.0)
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

pub fn format_cost(usd: f64) -> String {
    if usd >= 100.0 {
        format!("${usd:.2}")
    } else {
        format!("${usd:.4}")
    }
}

pub fn truncate_chars(text: &str, max: usize) -> String {
    let mut out: String = text.chars().take(max).collect();
    if text.chars().count() > max {
        out.push('…');
    }
    out
}

pub fn truncate_tail(text: &str, max: usize) -> String {
    let count = text.chars().count();
    if count <= max {
        text.to_string()
    } else {
        let skip = count - max;
        format!("…{}", text.chars().skip(skip).collect::<String>())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formatos_legibles() {
        assert_eq!(format_duration(420), "420 µs");
        assert_eq!(format_duration(12_340), "12.3 ms");
        assert_eq!(format_duration(2_500_000), "2.50 s");
        assert_eq!(format_tokens(999), "999");
        assert_eq!(format_tokens(1_500), "1.5k");
        assert_eq!(format_tokens(12_000), "12k");
        assert_eq!(format_cost(0.00042), "$0.0004");
        assert_eq!(truncate_chars("hola mundo", 4), "hola…");
    }
}
