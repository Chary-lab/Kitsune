//! Línea de tiempo del chat (columna útil de 752px centrada en 800px): mensajes
//! del usuario en burbuja glass sutil, respuestas del asistente directamente
//! sobre el lienzo ahumado, markdown ligero con bloques de código glass + botón
//! «Copiar», razonamiento y herramientas Blood como filas inline sin borde con
//! chevron `>`, y diffs/checkpoints.

use crate::app::AppView;
use crate::state::{Checkpoint, UiMessage};
use crate::theme;
use crate::ui::blood_tool_card;
use crate::ui::icons::{self, IconName};
use crate::ui::{format_tokens, truncate_chars};
use gpui::{
    AnyElement, ClickEvent, Context, IntoElement, ParentElement, SharedString, Styled, div, list,
    prelude::*, px,
};

pub fn render(view: &AppView, _cx: &mut Context<AppView>) -> AnyElement {
    let weak = view.weak_self.clone();
    let list_state = view.list_state.clone();
    let list_el = list(list_state, move |ix, _window, cx| {
        let Some(entity) = weak.upgrade() else {
            return div().into_any_element();
        };
        entity.update(cx, |view, cx| view.render_message(ix, cx))
    });
    div()
        .w_full()
        .flex_1()
        .min_h_0()
        .child(list_el.w_full().h_full())
        .into_any_element()
}

/// `true` si `msg` es un paso del asistente ya cerrado y sin texto,
/// razonamiento, herramientas ni error: una cáscara vacía («paso N») que no
/// debe ocupar espacio ni pintar cabecera.
fn is_empty_assistant_shell(msg: &UiMessage) -> bool {
    match msg {
        UiMessage::Assistant {
            text,
            reasoning,
            reasoning_active,
            tools,
            streaming,
            error,
            ..
        } => {
            !*streaming
                && !*reasoning_active
                && error.is_none()
                && text.trim().is_empty()
                && reasoning.trim().is_empty()
                && tools.is_empty()
        }
        _ => false,
    }
}

pub fn render_message(
    msg: UiMessage,
    checkpoints: &[Checkpoint],
    plan: bool,
    show_reasoning: bool,
    cx: &mut Context<AppView>,
) -> AnyElement {
    if is_empty_assistant_shell(&msg) {
        return div().into_any_element();
    }
    // La raíz de un ítem de `list()` ocupa siempre todo el ancho: `mx_auto`
    // se ignora en la raíz (Taffy), así que centramos con un contenedor flex y
    // una columna hija de 752px alineada exactamente con el composer.
    let row = div()
        .w_full()
        .flex()
        .flex_row()
        .justify_center()
        .px(px(24.))
        .py(px(6.));
    let content = div().w_full().max_w(theme::CHAT_COLUMN_WIDTH).min_w_0();
    match msg {
        UiMessage::User { text, .. } => row
            .child(
                content.flex().flex_row().justify_end().child(
                    div()
                        .min_w_0()
                        .max_w(px(620.))
                        .overflow_hidden()
                        .px(px(14.))
                        .py(px(10.))
                        .bg(theme::user_bubble())
                        .border_1()
                        .border_color(gpui::rgba(0xFFFFFF0D))
                        .rounded(px(14.))
                        .text_size(px(13.5))
                        .line_height(px(21.))
                        .text_color(theme::text())
                        .whitespace_normal()
                        .child(text),
                ),
            )
            .into_any_element(),
        UiMessage::Assistant {
            id,
            turn_id,
            iteration,
            reasoning,
            reasoning_open,
            reasoning_active,
            think_secs,
            think_started,
            text,
            tools,
            streaming,
            verified,
            stop_label,
            error,
            ..
        } => {
            // Sin caja envolvente: la respuesta vive directamente sobre el lienzo.
            let mut col = div().w_full().flex().flex_col().gap(px(10.));

            // ----- Cabecera ligera -----
            let mut badges = div().flex().flex_row().items_center().gap(px(8.));
            if streaming {
                badges = badges.child(
                    div()
                        .text_size(px(11.5))
                        .text_color(theme::mode_accent(plan))
                        .child("generando…"),
                );
            }
            if let Some(stop) = &stop_label {
                badges = badges.child(
                    div()
                        .text_size(px(11.5))
                        .text_color(theme::text_faint())
                        .child(stop.clone()),
                );
            }
            if let Some(v) = verified {
                let (label, color, icon_name) = if v {
                    ("verificado", theme::success(), IconName::Check)
                } else {
                    ("sin verificar", theme::warning(), IconName::Warning)
                };
                badges = badges.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.))
                        .child(icons::icon(icon_name, 12.0, color))
                        .child(div().text_size(px(11.5)).text_color(color).child(label)),
                );
            }
            let cp_count = checkpoints.iter().filter(|c| c.turn_id == turn_id).count();
            if stop_label.is_some() && cp_count > 0 {
                badges = badges.child(
                    div()
                        .id(SharedString::from(format!("rewind-{turn_id}-{id}")))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.))
                        .px(px(7.))
                        .py(px(2.))
                        .rounded(px(7.))
                        .bg(theme::mode_selected_row(plan))
                        .text_size(px(11.5))
                        .text_color(theme::text_muted())
                        .cursor_pointer()
                        .hover(|s| s.bg(theme::card_hover()).text_color(theme::text()))
                        .on_click(cx.listener(
                            move |this: &mut AppView, _: &ClickEvent, _window, cx| {
                                this.restore_checkpoint(turn_id, cx);
                            },
                        ))
                        .child(icons::icon(IconName::Rewind, 12.0, theme::text_muted()))
                        .child(format!("Restaurar checkpoint ({cp_count})")),
                );
            }
            let header = div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .flex_wrap()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(7.))
                        .child(crate::ui::fox_logo::render(14.0))
                        .child(
                            div()
                                .text_size(px(12.))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme::text_muted())
                                .child("Kitsune"),
                        )
                        // El número de paso solo aporta cuando hay varios pasos
                        // (bucle de herramientas); en una respuesta única sobra.
                        .when(iteration > 1, |el| {
                            el.child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(theme::text_dim())
                                    .child(format!("paso {iteration}")),
                            )
                        }),
                )
                .child(badges);
            col = col.child(header);

            // ----- Kitsune Thought: fila inline sin borde, chevron `>` -----
            // Si el usuario desactiva el razonamiento en Ajustes → Apariencia,
            // el chat solo muestra el mensaje final (sin fila ni bloque).
            if show_reasoning && (!reasoning.trim().is_empty() || reasoning_active) {
                let open = reasoning_open;
                let toggle_id = id;
                let live_secs = if reasoning_active {
                    think_started
                        .map(|t| t.elapsed().as_secs_f32())
                        .unwrap_or(think_secs)
                } else {
                    think_secs
                };
                let preview = truncate_chars(reasoning.trim(), 90).replace('\n', " ");
                let toggle = div()
                    .id(SharedString::from(format!("reason-{toggle_id}")))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .px(px(6.))
                    .py(px(4.))
                    .rounded(px(7.))
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::hover_row()))
                    .on_click(cx.listener(
                        move |this: &mut AppView, _: &ClickEvent, _window, cx| {
                            this.toggle_reasoning(toggle_id);
                            cx.notify();
                        },
                    ))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.))
                            .min_w_0()
                            .flex_1()
                            .child(icons::icon(
                                if open {
                                    IconName::ChevronDown
                                } else {
                                    IconName::ChevronRight
                                },
                                12.0,
                                theme::text_dim(),
                            ))
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(if reasoning_active {
                                        theme::text_muted()
                                    } else {
                                        theme::text_faint()
                                    })
                                    .child("Kitsune Thought"),
                            )
                            .when(reasoning_active, |el| {
                                el.child(
                                    div()
                                        .text_size(px(11.5))
                                        .text_color(theme::mode_accent(plan))
                                        .child("· pensando…"),
                                )
                            })
                            .when(!open && !preview.is_empty(), |el| {
                                el.child(
                                    div()
                                        .min_w_0()
                                        .text_size(px(12.))
                                        .text_color(theme::text_dim())
                                        .whitespace_nowrap()
                                        .overflow_hidden()
                                        .text_ellipsis()
                                        .child(preview.clone()),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .flex_row()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(theme::text_dim())
                                    .child(format!("{live_secs:.1}s")),
                            ),
                    );
                col = col.child(toggle);
                if open {
                    // El cuerpo largo se acota a 260px con scroll vertical real
                    // (altura fija para que el contenedor sea desplazable y el
                    // final del razonamiento nunca quede cortado).
                    let reasoning_long =
                        reasoning.lines().count() > 12 || reasoning.chars().count() > 900;
                    let mut body = div()
                        .id(SharedString::from(format!("reason-body-{toggle_id}")))
                        .w_full()
                        .min_w_0()
                        .min_h_0()
                        .overflow_y_scroll()
                        .occlude()
                        .pl(px(13.))
                        .py(px(8.))
                        .pr(px(18.))
                        .ml(px(6.))
                        .bg(gpui::rgba(0xFFFFFF04))
                        .border_l_2()
                        .border_color(gpui::rgba(0xFFFFFF1A))
                        .rounded(px(6.))
                        .text_size(px(12.5))
                        .line_height(px(19.))
                        .text_color(theme::text_muted())
                        .whitespace_normal()
                        .child(reasoning.clone());
                    body = if reasoning_long {
                        body.h(px(260.))
                    } else {
                        body.max_h(px(260.))
                    };
                    col = col.child(body);
                }
            }

            // ----- Texto del asistente / estado de streaming -----
            if !text.trim().is_empty() {
                if streaming {
                    // Durante el streaming evitamos re-parsear markdown en cada
                    // delta: texto plano y, al terminar el turno, se formatea.
                    col = col.child(
                        div()
                            .w_full()
                            .min_w_0()
                            .overflow_hidden()
                            .text_size(px(13.5))
                            .line_height(px(21.))
                            .text_color(theme::text())
                            .whitespace_normal()
                            .child(text.clone()),
                    );
                } else {
                    col = col.child(render_markdown_lite(&text, cx));
                }
            } else if streaming && tools.is_empty() && !reasoning_active {
                col = col.child(
                    div()
                        .text_size(px(13.))
                        .text_color(theme::text_faint())
                        .child("Pensando y preparando la siguiente acción…"),
                );
            }

            // ----- Herramientas Blood como filas de línea de tiempo -----
            if !tools.is_empty() {
                let mut tool_col = div().flex().flex_col().gap(px(2.));
                for tool in &tools {
                    tool_col = tool_col.child(blood_tool_card::render(tool, cx));
                }
                col = col.child(tool_col);
            }

            if let Some(err) = &error {
                col = col.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_start()
                        .min_w_0()
                        .overflow_hidden()
                        .gap(px(8.))
                        .px(px(12.))
                        .py(px(8.))
                        .rounded(px(10.))
                        .bg(theme::danger_bg())
                        .text_size(px(12.5))
                        .text_color(theme::danger())
                        .whitespace_normal()
                        .child(icons::icon(IconName::Warning, 13.0, theme::danger()))
                        .child(div().flex_1().min_w_0().child(err.clone())),
                );
            }

            row.child(content.child(col)).into_any_element()
        }
        UiMessage::Compaction {
            before,
            after,
            summary,
            expanded,
            id: compaction_id,
        } => {
            // Id estable y único por mensaje (puede haber varias
            // compactaciones en la misma conversación).
            let comp_id = compaction_id;
            let toggle = div()
                .id(SharedString::from(format!("compaction-toggle-{comp_id}")))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .px(px(6.))
                .py(px(5.))
                .rounded(px(7.))
                .cursor_pointer()
                .hover(|s| s.bg(theme::hover_row()))
                .on_click(
                    cx.listener(move |this: &mut AppView, _: &ClickEvent, _window, cx| {
                        this.toggle_compaction_by_id(compaction_id);
                        cx.notify();
                    }),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .child(icons::icon(
                            if expanded {
                                IconName::ChevronDown
                            } else {
                                IconName::ChevronRight
                            },
                            12.0,
                            theme::text_dim(),
                        ))
                        .child(icons::icon(
                            IconName::ListPlan,
                            12.0,
                            theme::mode_accent(plan),
                        ))
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(theme::text_muted())
                                .child(format!(
                                    "Contexto compactado · ~{} → ~{} tokens",
                                    format_tokens(before as u64),
                                    format_tokens(after as u64)
                                )),
                        ),
                );
            let mut col = div().flex().flex_col().gap(px(4.)).child(toggle);
            if expanded {
                col = col.child(
                    div()
                        .id(SharedString::from(format!("compaction-summary-{comp_id}")))
                        .ml(px(6.))
                        .min_w_0()
                        .p(px(14.))
                        .bg(gpui::rgba(0xFFFFFF05))
                        .border_1()
                        .border_color(gpui::rgba(0xFFFFFF0A))
                        .rounded(px(10.))
                        .max_h(px(280.))
                        .overflow_hidden()
                        .overflow_y_scroll()
                        .text_size(px(12.5))
                        .line_height(px(19.))
                        .text_color(theme::text_muted())
                        .whitespace_normal()
                        .child(summary),
                );
            }
            row.child(content.child(col)).into_any_element()
        }
        UiMessage::Notice { text, is_error, .. } => row
            .child(
                content.child(
                    div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .items_start()
                        .gap(px(7.))
                        .px(px(8.))
                        .py(px(5.))
                        .rounded(px(8.))
                        .when(is_error, |el| el.bg(theme::danger_bg()))
                        .text_size(px(12.))
                        .text_color(if is_error {
                            theme::danger()
                        } else {
                            theme::text_faint()
                        })
                        .whitespace_normal()
                        .child(icons::icon(
                            if is_error {
                                IconName::Warning
                            } else {
                                IconName::Info
                            },
                            12.0,
                            if is_error {
                                theme::danger()
                            } else {
                                theme::text_dim()
                            },
                        ))
                        .child(div().flex_1().min_w_0().child(text)),
                ),
            )
            .into_any_element(),
    }
}

/// Devuelve el núcleo de un token si parece una ruta de archivo mencionada.
fn path_core(token: &str) -> Option<&str> {
    let core = token.trim_matches(|c: char| {
        matches!(
            c,
            '`' | '"'
                | '\''
                | '('
                | ')'
                | '['
                | ']'
                | '{'
                | '}'
                | ','
                | ';'
                | ':'
                | '!'
                | '?'
                | '.'
        )
    });
    if core.len() < 3
        || core.starts_with("http")
        || core.contains("://")
        || core.contains('@')
        || core.contains("...")
    {
        return None;
    }
    let has_sep = core.contains('/') || core.contains('\\');
    let ext = core.rsplit('.').next().unwrap_or("");
    let has_ext = core.contains('.')
        && !ext.is_empty()
        && ext.len() <= 5
        && ext.chars().all(|c| c.is_ascii_alphanumeric());
    if (has_sep || has_ext) && core.chars().any(|c| c.is_ascii_alphanumeric()) {
        Some(core)
    } else {
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum InlineToken {
    Text(String),
    Bold(String),
    Code(String),
    Link { label: String, url: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TextPiece {
    Word(String),
    Space(usize),
}

/// Parte una cadena en palabras y runs de espacios para el render inline con wrap.
fn split_text_pieces(text: &str) -> Vec<TextPiece> {
    let mut out = Vec::new();
    let mut word = String::new();
    let mut spaces = 0usize;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !word.is_empty() {
                out.push(TextPiece::Word(std::mem::take(&mut word)));
            }
            spaces += 1;
        } else {
            if spaces > 0 {
                out.push(TextPiece::Space(spaces));
                spaces = 0;
            }
            word.push(ch);
        }
    }
    if !word.is_empty() {
        out.push(TextPiece::Word(word));
    }
    if spaces > 0 {
        out.push(TextPiece::Space(spaces));
    }
    out
}

/// Parser inline mínimo: `**negrita**`, `` `código` `` y `[texto](url)`.
/// Los delimitadores sin cerrar se conservan como texto literal.
fn parse_inline(text: &str) -> Vec<InlineToken> {
    let mut out: Vec<InlineToken> = Vec::new();
    let mut plain = String::new();
    let flush_plain = |plain: &mut String, out: &mut Vec<InlineToken>| {
        if !plain.is_empty() {
            out.push(InlineToken::Text(std::mem::take(plain)));
        }
    };
    let mut i = 0usize;
    while i < text.len() {
        let rest = &text[i..];
        if rest.starts_with("**")
            && let Some(end) = rest[2..].find("**")
            && end > 0
        {
            flush_plain(&mut plain, &mut out);
            out.push(InlineToken::Bold(rest[2..2 + end].to_string()));
            i += 2 + end + 2;
            continue;
        }
        if rest.starts_with('`')
            && let Some(end) = rest[1..].find('`')
            && end > 0
        {
            flush_plain(&mut plain, &mut out);
            out.push(InlineToken::Code(rest[1..1 + end].to_string()));
            i += 1 + end + 1;
            continue;
        }
        if rest.starts_with('[')
            && let Some(close_label) = rest.find(']')
        {
            let after = &rest[close_label + 1..];
            if let Some(after_paren) = after.strip_prefix('(')
                && let Some(close_url) = after_paren.find(')')
            {
                let label = &rest[1..close_label];
                let url = &after_paren[..close_url];
                if !label.is_empty() && !url.is_empty() {
                    flush_plain(&mut plain, &mut out);
                    out.push(InlineToken::Link {
                        label: label.to_string(),
                        url: url.to_string(),
                    });
                    i += close_label + 1 + 1 + close_url + 1;
                    continue;
                }
            }
        }
        if let Some(ch) = rest.chars().next() {
            plain.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    flush_plain(&mut plain, &mut out);
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ListMarker {
    Bullet,
    Ordered(String),
}

/// Detecta un ítem de lista `- `, `* ` o `1. ` y devuelve marcador + contenido.
fn parse_list_item(line: &str) -> Option<(ListMarker, &str)> {
    let trimmed = line.trim_start();
    if let Some(rest) = trimmed.strip_prefix("- ") {
        return Some((ListMarker::Bullet, rest.trim_start()));
    }
    if let Some(rest) = trimmed.strip_prefix("* ") {
        return Some((ListMarker::Bullet, rest.trim_start()));
    }
    let digits = trimmed.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits > 0 && digits <= 4 {
        let rest = &trimmed[digits..];
        if let Some(content) = rest.strip_prefix(". ") {
            return Some((
                ListMarker::Ordered(trimmed[..digits + 1].to_string()),
                content.trim_start(),
            ));
        }
    }
    None
}

/// Detecta encabezados `# `, `## `, `### ` y devuelve (nivel, contenido).
fn heading_level(line: &str) -> Option<(usize, &str)> {
    let trimmed = line.trim_start();
    for level in (1..=3).rev() {
        let prefix = format!("{} ", "#".repeat(level));
        if let Some(rest) = trimmed.strip_prefix(prefix.as_str()) {
            return Some((level, rest.trim()));
        }
    }
    None
}

/// Solo abrimos en el navegador esquemas externos seguros.
fn is_external_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("mailto:")
}

/// Render mínimo de texto: encabezados, listas, párrafos con rutas clicables,
/// énfasis inline (`**negrita**`, `` `código` ``, `[enlace](url)`) y bloques
/// ```código``` en tarjetas glass con cabecera, etiqueta y botón «Copiar».
fn render_markdown_lite(text: &str, cx: &mut Context<AppView>) -> AnyElement {
    let mut col = div().flex().flex_col().gap(px(8.)).min_w_0();
    let mut buffer = String::new();
    let mut in_code = false;
    let mut code_lang = String::new();
    let mut code_block_idx = 0usize;

    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            if in_code {
                col = col.child(render_code_block(&buffer, &code_lang, code_block_idx, cx));
                code_block_idx += 1;
                buffer.clear();
                in_code = false;
                code_lang.clear();
            } else {
                col = append_paragraph(col, &buffer, cx);
                buffer.clear();
                in_code = true;
                code_lang = trimmed.trim_start_matches('`').trim().to_string();
            }
            continue;
        }
        buffer.push_str(line);
        buffer.push('\n');
    }
    if in_code {
        // Bloque sin cerrar (p. ej. corte de la respuesta): se pinta igualmente.
        col = col.child(render_code_block(&buffer, &code_lang, code_block_idx, cx));
    } else {
        col = append_paragraph(col, &buffer, cx);
    }
    col.into_any_element()
}

fn append_paragraph(col: gpui::Div, buffer: &str, cx: &mut Context<AppView>) -> gpui::Div {
    if buffer.trim().is_empty() {
        return col;
    }
    let mut lines_col = div().flex().flex_col().gap(px(4.)).min_w_0();
    for (idx, line) in buffer.trim_end().lines().enumerate() {
        lines_col = lines_col.child(render_text_line(line, idx, cx));
    }
    col.child(lines_col)
}

fn render_code_block(
    code: &str,
    lang: &str,
    block_id: usize,
    cx: &mut Context<AppView>,
) -> AnyElement {
    let code_text = code.trim_end().to_string();
    let copy_text = code_text.clone();
    let lang_label = if lang.trim().is_empty() {
        "código".to_string()
    } else {
        lang.trim().to_lowercase()
    };
    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.))
        .w_full()
        .min_w_0()
        .px(px(12.))
        .py(px(6.))
        .border_b_1()
        .border_color(theme::border())
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(10.5))
                .line_height(px(14.))
                .font_family("Consolas")
                .text_color(theme::text_faint())
                .whitespace_nowrap()
                .overflow_hidden()
                .text_ellipsis()
                .child(lang_label),
        )
        .child(
            div()
                .id(SharedString::from(format!("md-copy-{block_id}")))
                .flex_none()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.))
                .px(px(6.))
                .py(px(3.))
                .rounded(px(6.))
                .text_size(px(11.))
                .text_color(theme::text_muted())
                .cursor_pointer()
                .hover(|s| s.bg(theme::hover_row()).text_color(theme::text()))
                .on_click(
                    cx.listener(move |_: &mut AppView, _: &ClickEvent, _window, cx| {
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(copy_text.clone()));
                    }),
                )
                .child(icons::icon(IconName::Copy, 11.0, theme::text_muted()))
                .child("Copiar"),
        );
    div()
        .id(SharedString::from(format!("md-code-{block_id}")))
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .overflow_hidden()
        .bg(theme::code_bg())
        .border_1()
        .border_color(theme::border())
        .rounded(px(10.))
        .child(header)
        .child(
            div()
                .id(SharedString::from(format!("md-code-scroll-{block_id}")))
                .w_full()
                .min_w_0()
                .max_h(px(400.))
                .overflow_x_scroll()
                .overflow_y_scroll()
                .px(px(12.))
                .py(px(10.))
                .child(
                    div()
                        .flex_none()
                        .whitespace_nowrap()
                        .text_size(px(12.5))
                        .line_height(px(19.))
                        .font_family("Consolas")
                        .text_color(theme::text())
                        .child(code_text),
                ),
        )
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_inline_row(
    tokens: Vec<InlineToken>,
    font_size: f32,
    line_height: f32,
    base_weight: gpui::FontWeight,
    detect_paths: bool,
    line_idx: usize,
    cx: &mut Context<AppView>,
) -> AnyElement {
    let mut row = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center();
    let mut tok_idx = 0usize;
    let mut link_idx = 0usize;
    for token in tokens {
        match token {
            InlineToken::Text(text) => {
                for piece in split_text_pieces(&text) {
                    match piece {
                        TextPiece::Space(count) => {
                            // Espacio medido de forma determinista (≈0.28em) para
                            // que el wrap en flex conserve la separación natural.
                            let width = font_size * 0.28 * count as f32;
                            row = row.child(div().flex_none().w(px(width)).h(px(1.)));
                        }
                        TextPiece::Word(word) => {
                            let detected = if detect_paths { path_core(&word) } else { None };
                            if let Some(core) = detected {
                                let path = core.replace('\\', "/");
                                row = row.child(
                                    div()
                                        .id(SharedString::from(format!(
                                            "msg-path-{line_idx}-{tok_idx}"
                                        )))
                                        .flex_none()
                                        .text_size(px(font_size))
                                        .line_height(px(line_height))
                                        .font_weight(base_weight)
                                        .text_color(theme::text_muted())
                                        .whitespace_nowrap()
                                        .cursor_pointer()
                                        .hover(|s| s.text_color(theme::text()))
                                        .on_click(cx.listener(
                                            move |this: &mut AppView,
                                                  _: &ClickEvent,
                                                  _window,
                                                  cx| {
                                                this.open_inspector_file(&path, false, cx);
                                            },
                                        ))
                                        .child(word),
                                );
                            } else {
                                row = row.child(
                                    div()
                                        .flex_none()
                                        .text_size(px(font_size))
                                        .line_height(px(line_height))
                                        .font_weight(base_weight)
                                        .text_color(theme::text())
                                        .whitespace_nowrap()
                                        .child(word),
                                );
                            }
                            tok_idx += 1;
                        }
                    }
                }
            }
            InlineToken::Bold(inner) => {
                row = row.child(
                    div()
                        .flex_none()
                        .text_size(px(font_size))
                        .line_height(px(line_height))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme::text())
                        .whitespace_nowrap()
                        .child(inner),
                );
            }
            InlineToken::Code(inner) => {
                row = row.child(
                    div()
                        .flex_none()
                        .font_family("Consolas")
                        .text_size(px((font_size - 1.0).max(10.0)))
                        .line_height(px(line_height - 1.0))
                        .px(px(3.))
                        .py(px(0.5))
                        .rounded(px(4.))
                        .bg(theme::code_bg())
                        .text_color(theme::text())
                        .whitespace_nowrap()
                        .child(inner),
                );
            }
            InlineToken::Link { label, url } => {
                let mut link = div()
                    .id(SharedString::from(format!(
                        "msg-link-{line_idx}-{link_idx}"
                    )))
                    .flex_none()
                    .text_size(px(font_size))
                    .line_height(px(line_height))
                    .font_weight(base_weight)
                    .text_color(theme::accent())
                    .whitespace_nowrap()
                    .child(label);
                link_idx += 1;
                if is_external_url(&url) {
                    link = link
                        .cursor_pointer()
                        .underline()
                        .hover(|s| s.text_color(theme::text()))
                        .on_click(cx.listener(
                            move |_: &mut AppView, _: &ClickEvent, _window, cx| {
                                cx.open_url(url.as_str());
                            },
                        ));
                }
                row = row.child(link);
            }
        }
    }
    row.into_any_element()
}

fn render_text_line(line: &str, line_idx: usize, cx: &mut Context<AppView>) -> AnyElement {
    if line.trim().is_empty() {
        return div().h(px(6.)).into_any_element();
    }
    if let Some((level, content)) = heading_level(line) {
        let (size, lh, weight) = match level {
            1 => (18.0, 25.0, gpui::FontWeight::BOLD),
            2 => (16.0, 23.0, gpui::FontWeight::SEMIBOLD),
            _ => (14.5, 21.0, gpui::FontWeight::SEMIBOLD),
        };
        return div()
            .w_full()
            .min_w_0()
            .pt(px(2.))
            .child(render_inline_row(
                parse_inline(content),
                size,
                lh,
                weight,
                false,
                line_idx,
                cx,
            ))
            .into_any_element();
    }
    if let Some((marker, content)) = parse_list_item(line) {
        let (marker_text, marker_color) = match marker {
            ListMarker::Bullet => ("•".to_string(), theme::text_dim()),
            ListMarker::Ordered(number) => (number, theme::text_faint()),
        };
        return div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_row()
            .items_start()
            .pl(px(6.))
            .gap(px(4.))
            .child(
                div()
                    .w(px(22.))
                    .flex_none()
                    .text_size(px(13.5))
                    .line_height(px(21.))
                    .text_color(marker_color)
                    .child(marker_text),
            )
            .child(div().flex_1().min_w_0().child(render_inline_row(
                parse_inline(content),
                13.5,
                21.0,
                gpui::FontWeight::NORMAL,
                true,
                line_idx,
                cx,
            )))
            .into_any_element();
    }
    render_inline_row(
        parse_inline(line),
        13.5,
        21.0,
        gpui::FontWeight::NORMAL,
        true,
        line_idx,
        cx,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parsea_inline_basico() {
        assert_eq!(
            parse_inline("Hola **mundo** `x` [web](https://example.com)"),
            vec![
                InlineToken::Text("Hola ".to_string()),
                InlineToken::Bold("mundo".to_string()),
                InlineToken::Text(" ".to_string()),
                InlineToken::Code("x".to_string()),
                InlineToken::Text(" ".to_string()),
                InlineToken::Link {
                    label: "web".to_string(),
                    url: "https://example.com".to_string(),
                },
            ]
        );
    }

    #[test]
    fn delimitadores_sin_cerrar_quedan_literales() {
        assert_eq!(
            parse_inline("**abierto"),
            vec![InlineToken::Text("**abierto".to_string())]
        );
        assert_eq!(
            parse_inline("`codigo"),
            vec![InlineToken::Text("`codigo".to_string())]
        );
        assert_eq!(
            parse_inline("[texto](sin_cierre"),
            vec![InlineToken::Text("[texto](sin_cierre".to_string())]
        );
        assert_eq!(
            parse_inline("****"),
            vec![InlineToken::Text("****".to_string())]
        );
        assert!(parse_inline("").is_empty());
    }

    #[test]
    fn detecta_listas_y_encabezados() {
        assert_eq!(parse_list_item("- uno"), Some((ListMarker::Bullet, "uno")));
        assert_eq!(parse_list_item("* dos"), Some((ListMarker::Bullet, "dos")));
        assert_eq!(
            parse_list_item("1. tres"),
            Some((ListMarker::Ordered("1.".to_string()), "tres"))
        );
        assert_eq!(parse_list_item("-sin espacio"), None);
        assert_eq!(parse_list_item("1.sindos"), None);
        assert_eq!(heading_level("# Título"), Some((1, "Título")));
        assert_eq!(heading_level("## Sección"), Some((2, "Sección")));
        assert_eq!(heading_level("### Detalle"), Some((3, "Detalle")));
        assert_eq!(heading_level("#### fuera"), None);
        assert_eq!(heading_level("#sin espacio"), None);
    }

    #[test]
    fn detecta_esquemas_externos_seguros() {
        assert!(is_external_url("https://example.com"));
        assert!(is_external_url("HTTP://example.com"));
        assert!(is_external_url("mailto:a@b.com"));
        assert!(!is_external_url("javascript:alert(1)"));
        assert!(!is_external_url("crates/src/main.rs"));
    }

    #[test]
    fn parte_palabras_y_espacios() {
        assert_eq!(
            split_text_pieces("a  b c"),
            vec![
                TextPiece::Word("a".to_string()),
                TextPiece::Space(2),
                TextPiece::Word("b".to_string()),
                TextPiece::Space(1),
                TextPiece::Word("c".to_string()),
            ]
        );
    }

    #[test]
    fn detecta_rutas_en_tokens() {
        assert_eq!(path_core("crates/app.rs,"), Some("crates/app.rs"));
        assert!(path_core("https://example.com").is_none());
    }

    fn assistant_step(
        text: &str,
        reasoning: &str,
        streaming: bool,
        error: Option<&str>,
    ) -> UiMessage {
        UiMessage::Assistant {
            id: 1,
            turn_id: 1,
            iteration: 1,
            reasoning: reasoning.to_string(),
            reasoning_open: false,
            reasoning_active: false,
            think_secs: 0.0,
            think_started: None,
            text: text.to_string(),
            tools: Vec::new(),
            streaming,
            verified: None,
            stop_label: None,
            error: error.map(str::to_string),
        }
    }

    #[test]
    fn oculta_pasos_vacios_del_asistente() {
        assert!(is_empty_assistant_shell(&assistant_step(
            "", "", false, None
        )));
        assert!(is_empty_assistant_shell(&assistant_step(
            "  \n\t", "   ", false, None
        )));
        assert!(!is_empty_assistant_shell(&assistant_step(
            "hola", "", false, None
        )));
        assert!(!is_empty_assistant_shell(&assistant_step(
            "", "pienso", false, None
        )));
        assert!(!is_empty_assistant_shell(&assistant_step(
            "", "", true, None
        )));
        assert!(!is_empty_assistant_shell(&assistant_step(
            "",
            "",
            false,
            Some("fallo")
        )));
        assert!(!is_empty_assistant_shell(&UiMessage::User {
            text: "hola".into()
        }));
    }
}
