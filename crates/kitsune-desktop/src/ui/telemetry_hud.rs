//! HUD de telemetría en vivo, discreto y sin caja: TPS, TTFT, contexto usado,
//! ahorro de tokens, caché, coste de sesión/turno y modo activo.

use gpui::{AnyElement, IntoElement, ParentElement, Styled, div, px, rgba};

use crate::state::AppState;
use crate::theme;
use crate::ui::context_panel;
use crate::ui::{format_cost, format_tokens};

fn metric(label: &str, value: String, color: gpui::Rgba) -> AnyElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(5.))
        .flex_none()
        .child(
            div()
                .text_size(px(11.))
                .text_color(theme::text_dim())
                .child(label.to_string()),
        )
        .child(
            div()
                .text_size(px(11.5))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(color)
                .whitespace_nowrap()
                .child(value),
        )
        .into_any_element()
}

fn separator() -> AnyElement {
    div()
        .w(px(1.))
        .h(px(11.))
        .bg(rgba(0xFFFFFF0F))
        .flex_none()
        .into_any_element()
}

pub fn render(state: &AppState) -> AnyElement {
    let telemetry = &state.telemetry;
    let tps = if telemetry.tps > 0.0 {
        format!("{:.1} tok/s", telemetry.tps)
    } else {
        "—".to_string()
    };
    let ttft = telemetry
        .ttft_ms
        .map(|ms| format!("{ms} ms"))
        .unwrap_or_else(|| "—".to_string());
    // El anillo y el porcentaje solo tienen sentido si el modelo publica su
    // ventana de contexto; con capacidad desconocida (0) se muestra el uso en
    // tokens absolutos y el anillo queda en `text_dim`.
    let window = telemetry.context_window;
    let window_known = window > 0;
    let pct = if window_known {
        state.context_percent().clamp(0.0, 100.0)
    } else {
        0.0
    };
    let used = telemetry
        .context_tokens
        .max(state.context_breakdown.total_tokens);
    let plan = state.agent_mode.is_plan();
    let ctx_color = if !window_known {
        theme::text_dim()
    } else if pct > 85.0 {
        theme::danger()
    } else if pct > 60.0 {
        theme::warning()
    } else {
        theme::mode_accent(plan)
    };
    let ctx_text = if window_known {
        format!(
            "{pct:.0}% · {} / {}",
            format_tokens(used),
            format_tokens(window)
        )
    } else {
        format!("{} tokens", format_tokens(used))
    };
    let saved = state.saved_tokens();
    let cache_label = state
        .cache_hit_percent()
        .map(|p| format!("{p:.1}%"))
        .unwrap_or_else(|| "—".to_string());
    let status_color = if state.busy {
        theme::mode_accent(plan)
    } else {
        theme::text_dim()
    };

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
        .pt(px(2.))
        .pb(px(8.))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(5.))
                .flex_none()
                .child(div().w(px(5.)).h(px(5.)).rounded(px(999.)).bg(status_color))
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(if state.busy {
                            status_color
                        } else {
                            theme::text_faint()
                        })
                        .child(if state.busy { "trabajando" } else { "listo" }),
                ),
        )
        .child(separator())
        .child(metric("TPS", tps, theme::text()))
        .child(metric("TTFT", ttft, theme::text_muted()))
        .child(separator())
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .flex_none()
                .child(context_panel::ring(pct, 14.0, 2.0, ctx_color))
                .child(
                    div()
                        .text_size(px(11.5))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(if window_known {
                            theme::text()
                        } else {
                            theme::text_muted()
                        })
                        .whitespace_nowrap()
                        .child(ctx_text),
                ),
        )
        .child(metric(
            "Ahorro",
            format!("{} tok", format_tokens(saved)),
            theme::text(),
        ))
        .child(metric("Caché", cache_label, theme::text_muted()))
        .child(separator())
        .child(metric(
            "Sesión",
            format_cost(telemetry.session_cost_usd),
            theme::text(),
        ))
        .child(metric(
            "Turno",
            format_cost(telemetry.turn_cost_usd),
            theme::text_muted(),
        ))
        .into_any_element()
}
