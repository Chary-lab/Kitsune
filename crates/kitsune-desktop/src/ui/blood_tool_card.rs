//! Fila de línea de tiempo para cada herramienta Blood: sin caja ni borde,
//! chevron `>` + icono de estado + nombre + comando + duración en ms. Al hacer
//! clic despliega una tarjeta glass con diff, salida y copia.

use crate::app::AppView;
use crate::state::{CardStatus, ToolCardView};
use crate::theme;
use crate::ui::icons::{self, IconName};
use crate::ui::{format_bytes, format_duration, format_tokens, truncate_chars};
use gpui::{
    AnyElement, ClickEvent, ClipboardItem, Context, IntoElement, ParentElement, SharedString,
    Styled, div, prelude::*, px,
};

pub fn render(card: &ToolCardView, cx: &mut Context<AppView>) -> AnyElement {
    let status_color = match card.status {
        CardStatus::Running => theme::text_muted(),
        CardStatus::Ok => theme::success(),
        CardStatus::Error => theme::danger(),
        CardStatus::Denied => theme::warning(),
        CardStatus::Cancelled => theme::text_dim(),
    };
    let status_icon = match card.status {
        CardStatus::Running => IconName::Refresh,
        CardStatus::Ok => IconName::Check,
        CardStatus::Error => IconName::Close,
        CardStatus::Denied => IconName::Warning,
        CardStatus::Cancelled => IconName::Stop,
    };
    let duration = if card.status == CardStatus::Running {
        "…".to_string()
    } else {
        format_duration(card.duration_us.max(1))
    };
    let saved = if card.saved_tokens > 0 {
        format!("↓ {} tok", format_tokens(card.saved_tokens as u64))
    } else {
        String::new()
    };
    let preview = truncate_chars(&card.cmd_preview, 96);
    let call_id = card.call_id.clone();
    let open_path = card
        .file_path
        .clone()
        .or_else(|| card.diff.as_ref().map(|d| d.path.clone()));
    let open_prefers_diff = card.diff.is_some();
    let has_diff = card.diff.is_some();

    // Zona clicable izquierda: chevron + estado + nombre + comando.
    let toggle_area = div()
        .id(SharedString::from(format!("tool-card-{}", card.call_id)))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(7.))
        .flex_1()
        .min_w_0()
        .h_full()
        .cursor_pointer()
        .on_click(
            cx.listener(move |this: &mut AppView, _: &ClickEvent, _window, cx| {
                this.toggle_tool(&call_id);
                cx.notify();
            }),
        )
        .child(icons::icon(
            if card.expanded {
                IconName::ChevronDown
            } else {
                IconName::ChevronRight
            },
            12.0,
            theme::text_dim(),
        ))
        .child(icons::icon(status_icon, 13.0, status_color))
        .child(
            div()
                .flex_none()
                .max_w(px(150.))
                .text_size(px(12.))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme::text_muted())
                .whitespace_nowrap()
                .overflow_hidden()
                .text_ellipsis()
                .child(truncate_chars(&card.tool, 28)),
        )
        .when(
            matches!(
                card.tool.as_str(),
                "exec_shell" | "blood_verify" | "blood_run"
            ),
            |el| el.child(icons::icon(IconName::Terminal, 11.0, theme::text_dim())),
        )
        .when(card.tool.as_str() == "create_project", |el| {
            el.child(icons::icon(IconName::Folder, 11.0, theme::text_dim()))
        })
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(12.))
                .text_color(theme::text_faint())
                .whitespace_nowrap()
                .overflow_hidden()
                .text_ellipsis()
                .child(preview),
        );

    let mut right = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.))
        .flex_none();
    if let Some(path) = open_path {
        right = right.child(
            div()
                .id(SharedString::from(format!("tool-open-{}", card.call_id)))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.))
                .px(px(6.))
                .py(px(2.))
                .rounded(px(6.))
                .text_size(px(11.5))
                .text_color(theme::text_muted())
                .cursor_pointer()
                .hover(|s| s.bg(theme::hover_row()).text_color(theme::text()))
                .on_click(
                    cx.listener(move |this: &mut AppView, _: &ClickEvent, _window, cx| {
                        this.open_inspector_file(&path, open_prefers_diff, cx);
                    }),
                )
                .child(icons::icon(IconName::File, 11.0, theme::text_muted()))
                .child("Abrir"),
        );
    }
    if card.status == CardStatus::Running {
        right = right.child(
            div()
                .text_size(px(11.5))
                .text_color(status_color)
                .child("ejecutando…"),
        );
    } else if matches!(card.status, CardStatus::Error | CardStatus::Denied) {
        right = right.child(
            div()
                .text_size(px(11.5))
                .text_color(status_color)
                .child(card.status.label()),
        );
    }
    if !saved.is_empty() {
        right = right.child(
            div()
                .text_size(px(11.5))
                .text_color(theme::success())
                .child(saved),
        );
    }
    right = right.child(
        div()
            .text_size(px(11.5))
            .font_family("Consolas")
            .text_color(theme::text_faint())
            .child(duration),
    );

    let header = div()
        .h(theme::TOOL_CARD_HEIGHT)
        .w_full()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.))
        .px(px(6.))
        .rounded(px(8.))
        .cursor_pointer()
        .when(card.expanded || has_diff, |el| {
            el.bg(gpui::rgba(0xFFFFFF07))
        })
        .hover(|style| style.bg(theme::hover_row()))
        .child(toggle_area)
        .child(right);

    if !card.expanded {
        return div()
            .w_full()
            .rounded(px(8.))
            .hover(|s| s.bg(theme::hover_row()))
            .child(header)
            .into_any_element();
    }

    // Cuerpo expandible: tarjeta glass con diff + salida / JSON crudo + artifact.
    let body_text = if !card.output.trim().is_empty() {
        card.output.clone()
    } else {
        let mut live = truncate_tail(&card.live_output, 6000);
        if !card.live_stderr.trim().is_empty() {
            if !live.trim().is_empty() {
                live.push('\n');
            }
            live.push_str("[stderr]\n");
            live.push_str(&truncate_tail(&card.live_stderr, 3000));
        }
        if live.trim().is_empty() {
            "(sin salida todavía)".to_string()
        } else {
            live
        }
    };
    let copy_text = body_text.clone();

    let mut body = div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(8.))
        .p(px(12.))
        .bg(theme::code_bg())
        .border_1()
        .border_color(gpui::rgba(0xFFFFFF0D))
        .rounded(px(10.));

    if let Some(diff) = &card.diff {
        let diff_header = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(8.))
            .w_full()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(11.5))
                    .text_color(theme::text_faint())
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .text_ellipsis()
                    .child(format!("diff · {}", diff.path)),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_none()
                    .gap(px(8.))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(theme::success())
                            .child(format!("+{}", diff.added)),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(theme::danger())
                            .child(format!("-{}", diff.removed)),
                    ),
            );
        body = body.child(diff_header);

        // Diff unificado real (contexto, eliminadas y añadidas), acotado en
        // líneas para mantener la fluidez del timeline.
        const MAX_TOOL_DIFF_LINES: usize = 36;
        let ops = crate::diff_util::diff_lines(&diff.before, &diff.after);
        let total_ops = ops.len();
        let mut diff_col = div()
            .flex()
            .flex_col()
            .gap(px(1.))
            .w_full()
            .text_size(px(12.))
            .font_family("Consolas");
        for op in ops.iter().take(MAX_TOOL_DIFF_LINES) {
            let (marker, line_color, bg, text) = match op {
                crate::diff_util::DiffOp::Equal(t) => {
                    (" ", theme::text_muted(), gpui::rgba(0x00000000), t)
                }
                crate::diff_util::DiffOp::Delete(t) => {
                    ("-", theme::danger(), theme::danger_bg(), t)
                }
                crate::diff_util::DiffOp::Insert(t) => {
                    ("+", theme::success(), theme::success_bg(), t)
                }
            };
            diff_col = diff_col.child(
                div()
                    .flex()
                    .flex_row()
                    .items_start()
                    .gap(px(6.))
                    .px(px(6.))
                    .rounded(px(4.))
                    .bg(bg)
                    .text_color(line_color)
                    .whitespace_normal()
                    .child(div().w(px(8.)).flex_none().child(marker))
                    .child(div().flex_1().min_w_0().child(truncate_chars(text, 180))),
            );
        }
        if total_ops > MAX_TOOL_DIFF_LINES {
            diff_col = diff_col.child(
                div()
                    .px(px(6.))
                    .text_size(px(11.))
                    .text_color(theme::text_dim())
                    .child(format!(
                        "… {} línea(s) más · abre el Inspector para ver el diff completo",
                        total_ops - MAX_TOOL_DIFF_LINES
                    )),
            );
        }
        body = body.child(diff_col);
    }

    let mut output_col = div()
        .id(SharedString::from(format!("tool-output-{}", card.call_id)))
        .min_w_0()
        .max_h(px(260.))
        .overflow_hidden()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(2.))
        .text_size(px(12.))
        .line_height(px(18.))
        .font_family("Consolas")
        .text_color(theme::text());
    let total_output_lines = body_text.lines().count();
    for line in body_text.lines().take(160) {
        output_col = output_col.child(div().min_w_0().whitespace_normal().overflow_hidden().child(
            if line.is_empty() {
                " ".to_string()
            } else {
                truncate_chars(line, 400)
            },
        ));
    }
    if total_output_lines > 160 {
        output_col = output_col.child(
            div()
                .px(px(6.))
                .py(px(2.))
                .text_size(px(11.))
                .text_color(theme::text_dim())
                .child(format!(
                    "… {} línea(s) de salida truncada · abre el Inspector para ver la salida completa",
                    total_output_lines - 160
                )),
        );
    }
    body = body.child(output_col);

    let mut footer = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.))
        .pt(px(4.));
    let mut info = format!(
        "{} · {} · {} → {} · {} tokens ahorrados",
        card.status.label(),
        format_bytes(card.raw_bytes),
        format_tokens(card.tokens_before as u64),
        format_tokens(card.tokens_after as u64),
        card.saved_tokens
    );
    if let Some(artifact) = &card.artifact {
        info.push_str(&format!(" · artifact: {artifact}"));
    }
    footer = footer.child(
        div()
            .flex_1()
            .min_w_0()
            .text_size(px(11.))
            .text_color(theme::text_dim())
            .whitespace_nowrap()
            .overflow_hidden()
            .text_ellipsis()
            .child(info),
    );
    let copy_button = div()
        .id(SharedString::from(format!("copy-tool-{}", card.call_id)))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.))
        .px(px(6.))
        .py(px(3.))
        .rounded(px(6.))
        .text_size(px(11.5))
        .text_color(theme::text_muted())
        .cursor_pointer()
        .hover(|s| s.bg(theme::hover_row()).text_color(theme::text()))
        .on_click(
            cx.listener(move |_: &mut AppView, _: &ClickEvent, _window, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(copy_text.clone()));
            }),
        )
        .child(icons::icon(IconName::Copy, 11.0, theme::text_muted()))
        .child("Copiar");
    footer = footer.child(copy_button);
    body = body.child(footer);

    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(4.))
        .child(header)
        .child(div().w_full().pl(px(12.)).child(body))
        .into_any_element()
}

fn truncate_tail(text: &str, max: usize) -> String {
    crate::ui::truncate_tail(text, max)
}
