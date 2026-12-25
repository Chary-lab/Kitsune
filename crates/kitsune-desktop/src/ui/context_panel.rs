//! Anillo de contexto estilo OpenCode (topbar + HUD) y panel desplegable con
//! desglose de tokens por categoría, composición apilada, timeline de lo
//! añadido en el tiempo, acierto de caché, ventana del modelo y acción
//! "Compactar contexto".
//!
//! La capacidad de la ventana puede ser desconocida (`context_window == 0`):
//! nunca se inventa un límite. En ese caso el anillo queda en `text_dim` con
//! progreso 0, se muestra `—` en lugar del porcentaje y los textos omiten
//! `/ ventana` (o dicen "capacidad desconocida").

use gpui::{
    AnyElement, ClickEvent, Context, IntoElement, ParentElement, PathBuilder, SharedString, Styled,
    canvas, div, point, prelude::*, px, relative, rgba,
};

use crate::app::AppView;
use crate::state::AppState;
use crate::theme;
use crate::ui::{
    format_cost, format_tokens, glass_modal, key_chip, specular_highlight, truncate_chars,
};

/// Máximo de pasos visibles en el timeline "Añadido en el tiempo".
const MAX_TIMELINE_STEPS: usize = 48;

/// Color sobrio por categoría de contexto sobre vidrio oscuro, armonizado con
/// la paleta de la mascota (carmesí, lavanda-índigo y rosa).
pub fn category_color(key: &str) -> gpui::Rgba {
    match key {
        "files" => rgba(0x60A5FAFF),
        "subagents" => rgba(0xA78BFAFF),
        "thinking" => rgba(0xFBBF24FF),
        "shell" => rgba(0x34D399FF),
        "images" => rgba(0xFF7FA3FF),
        "messages" => rgba(0x94A3B8FF),
        "tools" => rgba(0x8B93FFFF),
        "rules" => rgba(0xFF365EFF),
        "skills" => rgba(0x2DD4BFFF),
        "memory" => rgba(0xFACC15FF),
        "system" => rgba(0xA1A1AAFF),
        "repo_map" => rgba(0x818CF8FF),
        "mcp" => rgba(0xF87171FF),
        _ => rgba(0x94A3B8FF),
    }
}

/// Color del anillo/estado según ocupación y modo. Ventana desconocida → `text_dim`.
fn context_status_color(pct: f32, plan: bool, window_known: bool) -> gpui::Rgba {
    if !window_known {
        theme::text_dim()
    } else if pct > 85.0 {
        theme::danger()
    } else if pct > 60.0 {
        theme::warning()
    } else {
        theme::mode_accent(plan)
    }
}

/// Punto (x, y) del arco a `pct` (0..=100), partiendo del norte (-90°) en
/// sentido horario (y crece hacia abajo).
fn ring_arc_point(cx: f32, cy: f32, r: f32, pct: f32) -> (f32, f32) {
    let fraction = (pct / 100.0).clamp(0.0, 1.0);
    let angle = (-90.0 + 360.0 * fraction).to_radians();
    (cx + r * angle.cos(), cy + r * angle.sin())
}

/// Anillo de progreso circular dibujado con `gpui::canvas` + `PathBuilder::stroke`.
///
/// - Pista completa en `rgba(0xFFFFFF14)`.
/// - Arco de progreso desde arriba (-90°) en sentido horario (`sweep = true`),
///   con `large_arc = pct > 50`.
/// - En SVG un arco de 360° degenera (inicio == fin), así que el 100 % (y la
///   pista) se dibuja con dos semicírculos encadenados. Con `pct ≈ 0` no se
///   pinta arco de progreso.
pub fn ring(pct: f32, size: f32, stroke: f32, color: gpui::Rgba) -> AnyElement {
    let stroke = stroke.max(1.0);
    let side = px(size.max(stroke));
    let stroke_w = px(stroke);
    let pct = if pct.is_finite() {
        pct.clamp(0.0, 100.0)
    } else {
        0.0
    };

    canvas(
        move |bounds, _window, _cx| {
            let w = bounds.size.width.as_f32();
            let h = bounds.size.height.as_f32();
            let cx = bounds.origin.x.as_f32() + w * 0.5;
            let cy = bounds.origin.y.as_f32() + h * 0.5;
            let r = ((w.min(h) - stroke_w.as_f32()) * 0.5).max(0.5);
            let top = point(px(cx), px(cy - r));
            let bottom = point(px(cx), px(cy + r));
            let radii = point(px(r), px(r));

            // Pista: dos semicírculos horarios (norte → sur → norte).
            let mut track_builder = PathBuilder::stroke(stroke_w);
            track_builder.move_to(top);
            track_builder.arc_to(radii, px(0.), false, true, bottom);
            track_builder.arc_to(radii, px(0.), false, true, top);
            let track = track_builder.build().ok();

            let progress = if pct > 0.05 {
                let mut arc = PathBuilder::stroke(stroke_w);
                arc.move_to(top);
                if pct >= 99.95 {
                    // 100 %: dos semicírculos para cerrar el anillo completo.
                    arc.arc_to(radii, px(0.), false, true, bottom);
                    arc.arc_to(radii, px(0.), false, true, top);
                } else {
                    let (ex, ey) = ring_arc_point(cx, cy, r, pct);
                    arc.arc_to(radii, px(0.), pct > 50.0, true, point(px(ex), px(ey)));
                }
                arc.build().ok()
            } else {
                None
            };

            (track, progress)
        },
        move |_bounds, (track, progress), window, _cx| {
            if let Some(path) = track {
                window.paint_path(path, rgba(0xFFFFFF14));
            }
            if let Some(path) = progress {
                window.paint_path(path, color);
            }
        },
    )
    .w(side)
    .h(side)
    .flex_none()
    .into_any_element()
}

/// Fragmento compacto del footer del composer: anillo (15px) + porcentaje (o
/// `—` si la ventana es desconocida) + `·` + coste de sesión. El envoltorio
/// clickable y su `id` los añade `composer.rs`.
pub fn topbar_ring(state: &AppState, plan: bool) -> AnyElement {
    let telemetry = &state.telemetry;
    let window_known = telemetry.context_window > 0;
    let pct = if window_known {
        state.context_percent().clamp(0.0, 100.0)
    } else {
        0.0
    };
    let ring_color = context_status_color(pct, plan, window_known);
    let pct_label = if window_known {
        format!("{pct:.0}%")
    } else {
        "—".to_string()
    };
    let pct_color = if window_known {
        ring_color
    } else {
        theme::text_faint()
    };

    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.))
        .flex_none()
        .child(ring(pct, 15.0, 2.0, ring_color))
        .child(
            div()
                .font_family("Consolas")
                .text_size(px(11.5))
                .text_color(pct_color)
                .whitespace_nowrap()
                .child(pct_label),
        )
        .child(
            div()
                .text_size(px(11.5))
                .text_color(theme::text_dim())
                .child("·"),
        )
        .child(
            div()
                .font_family("Consolas")
                .text_size(px(11.5))
                .text_color(theme::text_faint())
                .whitespace_nowrap()
                .child(format_cost(telemetry.session_cost_usd)),
        )
        .into_any_element()
}

/// Altura (px) de una barra del timeline: 4..36 px proporcional al pico.
fn step_bar_height(added: u64, max_added: u64) -> f32 {
    if max_added == 0 {
        return 4.0;
    }
    let ratio = (added as f32 / max_added as f32).clamp(0.0, 1.0);
    4.0 + ratio * 32.0
}

/// Reparte categorías sobre `denominator` devolviendo `(clave, fracción 0..1)`
/// solo para las que tienen tokens > 0.
fn category_shares(rows: &[(&'static str, u64)], denominator: u64) -> Vec<(&'static str, f32)> {
    if denominator == 0 {
        return Vec::new();
    }
    rows.iter()
        .filter(|(_, tokens)| *tokens > 0)
        .map(|(key, tokens)| (*key, (*tokens as f32 / denominator as f32).clamp(0.0, 1.0)))
        .collect()
}

/// Porcentaje legible de `tokens` sobre `total` ("—" si no hay total).
fn format_share(tokens: u64, total: u64) -> String {
    if total == 0 {
        return "—".to_string();
    }
    let pct = tokens as f64 / total as f64 * 100.0;
    if tokens > 0 && pct < 0.1 {
        "<0.1%".to_string()
    } else if pct < 10.0 {
        format!("{pct:.1}%")
    } else {
        format!("{pct:.0}%")
    }
}

/// Texto del pie sobre la ventana. Con capacidad desconocida no se inventa un
/// límite ni se muestra umbral.
fn window_footer_text(window: u64, compact_pct: f32) -> String {
    if window == 0 {
        "Ventana desconocida (el proveedor no publica la capacidad)".to_string()
    } else {
        format!(
            "Ventana {} · umbral {:.0}%",
            format_tokens(window),
            compact_pct
        )
    }
}

fn section_title(title: &'static str) -> AnyElement {
    div()
        .w_full()
        .text_size(px(10.5))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(theme::text_faint())
        .whitespace_nowrap()
        .child(title)
        .into_any_element()
}

fn category_row(key: &'static str, label: &'static str, tokens: u64, total: u64) -> AnyElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(7.))
        .w_full()
        .h(px(20.))
        .child(
            div()
                .w(px(6.))
                .h(px(6.))
                .flex_none()
                .rounded(px(999.))
                .bg(category_color(key)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(11.5))
                .text_color(theme::text_muted())
                .whitespace_nowrap()
                .overflow_hidden()
                .text_ellipsis()
                .child(label),
        )
        .child(
            div()
                .flex_none()
                .font_family("Consolas")
                .text_size(px(11.))
                .text_color(theme::text())
                .whitespace_nowrap()
                .child(format_tokens(tokens)),
        )
        .child(
            div()
                .w(px(42.))
                .flex_none()
                .flex()
                .justify_end()
                .font_family("Consolas")
                .text_size(px(10.5))
                .text_color(theme::text_faint())
                .whitespace_nowrap()
                .child(format_share(tokens, total)),
        )
        .into_any_element()
}

fn total_row(label: &'static str, tokens: u64, total: u64) -> AnyElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.))
        .w_full()
        .pt(px(5.))
        .mt(px(2.))
        .border_t_1()
        .border_color(rgba(0xFFFFFF0A))
        .child(
            div()
                .text_size(px(11.))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme::text_faint())
                .whitespace_nowrap()
                .child(label),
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
                        .font_family("Consolas")
                        .text_size(px(11.))
                        .text_color(theme::text_muted())
                        .whitespace_nowrap()
                        .child(format_tokens(tokens)),
                )
                .child(
                    div()
                        .w(px(42.))
                        .flex()
                        .justify_end()
                        .font_family("Consolas")
                        .text_size(px(10.5))
                        .text_color(theme::text_faint())
                        .whitespace_nowrap()
                        .child(format_share(tokens, total)),
                ),
        )
        .into_any_element()
}

fn section(title: &'static str, rows: Vec<AnyElement>) -> AnyElement {
    let mut col = div()
        .flex()
        .flex_col()
        .gap(px(1.))
        .w_full()
        .child(section_title(title));
    for row in rows {
        col = col.child(row);
    }
    col.into_any_element()
}

fn compact_button(cx: &mut Context<AppView>, plan: bool) -> AnyElement {
    let accent = theme::mode_accent(plan);
    let soft = if plan {
        theme::plan_soft()
    } else {
        theme::fire_soft()
    };
    let border = if plan {
        theme::plan_border()
    } else {
        theme::fire_border()
    };
    let hover = if plan {
        theme::plan_hover()
    } else {
        theme::fire_hover()
    };
    div()
        .id("context-compact")
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .h(px(28.))
        .px(px(12.))
        .rounded(px(9.))
        .bg(soft)
        .border_1()
        .border_color(border)
        .text_size(px(11.5))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(accent)
        .whitespace_nowrap()
        .cursor_pointer()
        .hover(move |s| s.bg(hover))
        .on_click(
            cx.listener(|this: &mut AppView, _: &ClickEvent, _window, cx| {
                this.request_compact(cx);
                cx.notify();
            }),
        )
        .child("Compactar contexto")
        .into_any_element()
}

/// Panel desplegable de contexto (popover glass anclado bajo la topbar a la
/// derecha). Se cierra con Esc, clic fuera (backdrop) o toggle desde `app.rs`.
pub fn render_panel(view: &AppView, cx: &mut Context<AppView>, plan: bool) -> AnyElement {
    let state = &view.state;
    let telemetry = &state.telemetry;
    let breakdown = &state.context_breakdown;

    let window = telemetry.context_window;
    let window_known = window > 0;
    let used = telemetry.context_tokens.max(breakdown.total_tokens);
    let pct = if window_known {
        state.context_percent().clamp(0.0, 100.0)
    } else {
        0.0
    };
    let ring_color = context_status_color(pct, plan, window_known);

    // Denominador de porcentajes por categoría: `total_tokens` del desglose o,
    // si aún es 0, la suma de todas las categorías.
    let breakdown_sum = breakdown.files_tokens
        + breakdown.subagents_tokens
        + breakdown.thinking_tokens
        + breakdown.shell_tokens
        + breakdown.images_tokens
        + breakdown.messages_tokens
        + breakdown.tool_catalog_tokens
        + breakdown.rules_tokens
        + breakdown.skills_tokens
        + breakdown.memory_tokens
        + breakdown.system_tokens
        + breakdown.repo_map_tokens
        + breakdown.mcp_tokens;
    let total = if breakdown.total_tokens > 0 {
        breakdown.total_tokens
    } else {
        breakdown_sum
    };

    // ---------------- Cabecera ----------------
    let cache_line = state
        .cache_hit_percent()
        .map(|p| format!("Acierto caché {p:.2}%"))
        .unwrap_or_else(|| "Acierto caché —".to_string());
    let model_line = format!(
        "Modelo: {}",
        truncate_chars(&state.current_model_label(), 44)
    );

    let mut head_line = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(5.))
        .min_w_0()
        .overflow_hidden();
    if window_known {
        head_line = head_line
            .child(
                div()
                    .flex_none()
                    .font_family("Consolas")
                    .text_size(px(13.))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(ring_color)
                    .whitespace_nowrap()
                    .child(format!("{pct:.0}%")),
            )
            .child(
                div()
                    .flex_none()
                    .text_size(px(11.5))
                    .text_color(theme::text_dim())
                    .child("·"),
            )
            .child(
                div()
                    .min_w_0()
                    .font_family("Consolas")
                    .text_size(px(11.5))
                    .text_color(theme::text_muted())
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .text_ellipsis()
                    .child(format!(
                        "{} / {}",
                        format_tokens(used),
                        format_tokens(window)
                    )),
            );
    } else {
        head_line = head_line
            .child(
                div()
                    .flex_none()
                    .font_family("Consolas")
                    .text_size(px(13.))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(theme::text())
                    .whitespace_nowrap()
                    .child(format!("{} tokens", format_tokens(used))),
            )
            .child(
                div()
                    .flex_none()
                    .text_size(px(11.5))
                    .text_color(theme::text_dim())
                    .child("·"),
            )
            .child(
                div()
                    .min_w_0()
                    .text_size(px(11.5))
                    .text_color(theme::text_muted())
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .text_ellipsis()
                    .child("capacidad desconocida"),
            );
    }

    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(11.))
        .w_full()
        .child(ring(pct, 40.0, 4.0, ring_color))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(2.))
                .flex_1()
                .min_w_0()
                .child(head_line)
                .child(
                    div()
                        .w_full()
                        .text_size(px(11.))
                        .text_color(theme::text_faint())
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .text_ellipsis()
                        .child(cache_line),
                )
                .child(
                    div()
                        .w_full()
                        .text_size(px(11.))
                        .text_color(theme::text_faint())
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .text_ellipsis()
                        .child(model_line),
                ),
        )
        .child(key_chip("Esc"));

    // ---------------- Barra apilada por categorías ----------------
    // Con ventana conocida las fracciones se escalan a la ventana (el tramo
    // libre es capacidad disponible) y se marca el umbral de compactación; si
    // la ventana es desconocida se muestra solo la composición del desglose.
    let all_rows: [(&'static str, u64); 13] = [
        ("files", breakdown.files_tokens),
        ("subagents", breakdown.subagents_tokens),
        ("thinking", breakdown.thinking_tokens),
        ("shell", breakdown.shell_tokens),
        ("images", breakdown.images_tokens),
        ("messages", breakdown.messages_tokens),
        ("tools", breakdown.tool_catalog_tokens),
        ("rules", breakdown.rules_tokens),
        ("skills", breakdown.skills_tokens),
        ("memory", breakdown.memory_tokens),
        ("system", breakdown.system_tokens),
        ("repo_map", breakdown.repo_map_tokens),
        ("mcp", breakdown.mcp_tokens),
    ];
    let bar_denominator = if window_known {
        window.max(breakdown_sum)
    } else {
        breakdown_sum
    };
    let mut bar = div()
        .relative()
        .w_full()
        .h(px(6.))
        .rounded(px(999.))
        .bg(rgba(0xFFFFFF14))
        .overflow_hidden()
        .flex()
        .flex_row();
    for (key, share) in category_shares(&all_rows, bar_denominator) {
        bar = bar.child(div().h_full().w(relative(share)).bg(category_color(key)));
    }
    if window_known {
        let threshold = (state.compact_pct / 100.0).clamp(0.0, 1.0);
        bar = bar.child(
            div()
                .absolute()
                .top_0()
                .bottom_0()
                .left(relative(threshold))
                .w(px(1.))
                .bg(theme::text_dim()),
        );
    }

    // ---------------- Contexto usado ----------------
    let used_categories: [(&'static str, &'static str, u64); 6] = [
        ("files", "Archivos", breakdown.files_tokens),
        ("subagents", "Subagentes", breakdown.subagents_tokens),
        ("thinking", "Pensamiento", breakdown.thinking_tokens),
        ("shell", "Shell", breakdown.shell_tokens),
        ("images", "Imágenes", breakdown.images_tokens),
        ("messages", "Mensajes", breakdown.messages_tokens),
    ];
    let any_used = used_categories.iter().any(|(_, _, tokens)| *tokens > 0);
    let mut used_rows: Vec<AnyElement> = Vec::new();
    for (key, label, tokens) in used_categories {
        if any_used {
            if tokens == 0 {
                continue;
            }
        } else if key != "files" && key != "messages" {
            // Sin actividad: solo un par de filas base para que la sección no
            // quede vacía.
            continue;
        }
        used_rows.push(category_row(key, label, tokens, total));
    }
    used_rows.push(total_row("Total usado", breakdown.used_total(), total));
    let used_section = section("Contexto usado", used_rows);

    // ---------------- Configuración y reglas ----------------
    let config_categories: [(&'static str, &'static str, u64, bool); 7] = [
        (
            "tools",
            "Catálogo de herramientas",
            breakdown.tool_catalog_tokens,
            true,
        ),
        ("rules", "AGENTS.md (reglas)", breakdown.rules_tokens, true),
        ("system", "Sistema", breakdown.system_tokens, true),
        (
            "skills",
            "Habilidades (skills)",
            breakdown.skills_tokens,
            true,
        ),
        ("memory", "Memoria", breakdown.memory_tokens, true),
        (
            "repo_map",
            "Mapa del repositorio",
            breakdown.repo_map_tokens,
            false,
        ),
        ("mcp", "MCP", breakdown.mcp_tokens, false),
    ];
    let mut config_rows: Vec<AnyElement> = Vec::new();
    for (key, label, tokens, always) in config_categories {
        if !always && tokens == 0 {
            continue;
        }
        config_rows.push(category_row(key, label, tokens, total));
    }
    config_rows.push(total_row(
        "Total configuración",
        breakdown.config_total(),
        total,
    ));
    let config_section = section("Configuración y reglas", config_rows);

    // ---------------- Timeline "Añadido en el tiempo" ----------------
    let timeline: AnyElement = if state.context_steps.is_empty() {
        div()
            .w_full()
            .text_size(px(11.))
            .text_color(theme::text_faint())
            .child("Sin actividad todavía.")
            .into_any_element()
    } else {
        let skip = state.context_steps.len().saturating_sub(MAX_TIMELINE_STEPS);
        let recent = &state.context_steps[skip..];
        let peak = recent
            .iter()
            .map(|step| step.added_tokens)
            .max()
            .unwrap_or(0);
        let scale = peak.max(1);
        let accent = theme::mode_accent(plan);
        let last_idx = recent.len().saturating_sub(1);
        let mut chart = div()
            .flex()
            .flex_row()
            .items_end()
            .gap(px(1.5))
            .w_full()
            .h(px(36.))
            .overflow_hidden();
        for (idx, step) in recent.iter().enumerate() {
            let height = step_bar_height(step.added_tokens, scale);
            let color = if idx == last_idx {
                accent
            } else {
                accent.opacity(0.5)
            };
            chart = chart.child(
                div()
                    .flex_1()
                    .min_w(px(1.))
                    .h(px(height))
                    .rounded(px(1.5))
                    .bg(color),
            );
        }
        div()
            .flex()
            .flex_col()
            .gap(px(5.))
            .w_full()
            .child(chart)
            .child(
                div()
                    .w_full()
                    .text_size(px(10.5))
                    .text_color(theme::text_faint())
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .text_ellipsis()
                    .child(format!(
                        "{} pasos · pico +{}",
                        state.context_steps.len(),
                        format_tokens(peak)
                    )),
            )
            .into_any_element()
    };
    let mut timeline_rows: Vec<AnyElement> = Vec::new();
    timeline_rows.push(timeline);
    let timeline_section = section("Añadido en el tiempo", timeline_rows);

    // ---------------- Pie: Compactar + ventana + chips ----------------
    let mut action_row = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.))
        .w_full()
        .child(compact_button(cx, plan));
    if window_known {
        action_row = action_row.child(div().flex_1()).child(
            div()
                .min_w_0()
                .text_size(px(10.5))
                .text_color(theme::text_faint())
                .whitespace_nowrap()
                .overflow_hidden()
                .text_ellipsis()
                .child(window_footer_text(window, state.compact_pct)),
        );
    }

    let mut footer = div()
        .flex()
        .flex_col()
        .gap(px(7.))
        .w_full()
        .pt(px(9.))
        .border_t_1()
        .border_color(rgba(0xFFFFFF0A))
        .child(action_row);
    if !window_known {
        // Mensaje explícito de capacidad desconocida: se permite salto de línea
        // para no truncar la explicación en paneles estrechos.
        footer = footer.child(
            div()
                .w_full()
                .text_size(px(10.5))
                .text_color(theme::text_muted())
                .whitespace_normal()
                .child(window_footer_text(window, state.compact_pct)),
        );
    }

    let mut chips: Vec<AnyElement> = Vec::new();
    if let Some(ms) = telemetry.ttft_ms {
        chips.push(key_chip(format!("TTFT {ms} ms")));
    }
    if telemetry.tps > 0.0 {
        chips.push(key_chip(format!("TPS {:.1} tok/s", telemetry.tps)));
    }
    if !chips.is_empty() {
        let mut chip_row = div().flex().flex_row().items_center().gap(px(6.)).w_full();
        for chip in chips {
            chip_row = chip_row.child(chip);
        }
        footer = footer.child(chip_row);
    }

    // Contenido desplazable si la ventana es baja; el popover recorta con
    // `overflow_hidden` y el brillo especular queda fijo arriba.
    let content = div()
        .id(SharedString::from("context-scroll"))
        .flex()
        .flex_col()
        .gap(px(10.))
        .w_full()
        .min_h_0()
        .overflow_y_scroll()
        .child(header)
        .child(bar)
        .child(used_section)
        .child(config_section)
        .child(timeline_section)
        .child(footer);

    glass_modal()
        .id("context-popover")
        .absolute()
        .top(px(42.))
        .right(px(8.))
        .w(px(356.))
        .max_h(relative(0.86))
        .occlude()
        .flex()
        .flex_col()
        .p(px(14.))
        .overflow_hidden()
        .child(specular_highlight())
        .child(content)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paleta_de_categorias_estable() {
        assert_eq!(category_color("files"), rgba(0x60A5FAFF));
        assert_eq!(category_color("subagents"), rgba(0xA78BFAFF));
        assert_eq!(category_color("thinking"), rgba(0xFBBF24FF));
        assert_eq!(category_color("shell"), rgba(0x34D399FF));
        assert_eq!(category_color("images"), rgba(0xFF7FA3FF));
        assert_eq!(category_color("messages"), rgba(0x94A3B8FF));
        assert_eq!(category_color("tools"), rgba(0x8B93FFFF));
        assert_eq!(category_color("rules"), rgba(0xFF365EFF));
        assert_eq!(category_color("skills"), rgba(0x2DD4BFFF));
        assert_eq!(category_color("memory"), rgba(0xFACC15FF));
        assert_eq!(category_color("system"), rgba(0xA1A1AAFF));
        assert_eq!(category_color("repo_map"), rgba(0x818CF8FF));
        assert_eq!(category_color("mcp"), rgba(0xF87171FF));
        // Clave desconocida: gris neutro, nunca pánico.
        assert_eq!(category_color("otra"), rgba(0x94A3B8FF));
    }

    #[test]
    fn porcentajes_y_ventana() {
        assert_eq!(format_share(0, 0), "—");
        assert_eq!(format_share(25, 100), "25%");
        assert_eq!(format_share(5, 100), "5.0%");
        assert_eq!(format_share(1, 100_000), "<0.1%");
        assert_eq!(format_share(0, 100), "0.0%");
        assert_eq!(
            window_footer_text(0, 75.0),
            "Ventana desconocida (el proveedor no publica la capacidad)"
        );
        assert_eq!(
            window_footer_text(200_000, 75.0),
            "Ventana 200k · umbral 75%"
        );
    }

    #[test]
    fn color_de_estado_por_umbral_y_ventana() {
        assert_eq!(context_status_color(10.0, false, false), theme::text_dim());
        assert_eq!(context_status_color(10.0, false, true), theme::fire());
        assert_eq!(context_status_color(10.0, true, true), theme::accent());
        assert_eq!(context_status_color(61.0, false, true), theme::warning());
        assert_eq!(context_status_color(86.0, false, true), theme::danger());
        assert_eq!(context_status_color(100.0, true, true), theme::danger());
    }

    #[test]
    fn geometria_del_anillo() {
        let (x, y) = ring_arc_point(50.0, 50.0, 20.0, 0.0);
        assert!((x - 50.0).abs() < 0.01 && (y - 30.0).abs() < 0.01);
        let (x, y) = ring_arc_point(50.0, 50.0, 20.0, 25.0);
        assert!((x - 70.0).abs() < 0.01 && (y - 50.0).abs() < 0.01);
        let (x, y) = ring_arc_point(50.0, 50.0, 20.0, 50.0);
        assert!((x - 50.0).abs() < 0.01 && (y - 70.0).abs() < 0.01);
        let (x, y) = ring_arc_point(50.0, 50.0, 20.0, 75.0);
        assert!((x - 30.0).abs() < 0.01 && (y - 50.0).abs() < 0.01);
        let (x, y) = ring_arc_point(50.0, 50.0, 20.0, 100.0);
        assert!((x - 50.0).abs() < 0.01 && (y - 30.0).abs() < 0.01);
    }

    #[test]
    fn alturas_y_fracciones() {
        assert_eq!(step_bar_height(0, 0), 4.0);
        assert_eq!(step_bar_height(0, 100), 4.0);
        assert_eq!(step_bar_height(100, 100), 36.0);
        assert_eq!(step_bar_height(50, 100), 20.0);

        let rows = [("files", 30u64), ("messages", 10), ("mcp", 0)];
        let shares = category_shares(&rows, 100);
        assert_eq!(shares.len(), 2);
        assert_eq!(shares[0].0, "files");
        assert!((shares[0].1 - 0.3).abs() < 0.001);
        assert_eq!(shares[1].0, "messages");
        assert!(category_shares(&rows, 0).is_empty());
    }
}
