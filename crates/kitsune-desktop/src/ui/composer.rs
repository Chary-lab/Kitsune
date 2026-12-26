//! Composer Glass "Smoked Glass": tarjeta de cristal ahumado con acento lateral
//! de 2px según el modo (Carmesí Kitsune #FF365E para BUILD, Lavanda-Índigo
//! #8B93FF para PLAN),
//! controles internos 100% fantasma (cero cajas), botón glass compacto de envío
//! (↑ / ■ Stop) y popovers glass para `/` (comandos), `@` (archivos) y modelo.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, ClickEvent, Context, IntoElement, ParentElement, SharedString, Styled, div,
    prelude::*, px,
};
use gpui_component::input::{Input, Textarea};

use crate::agent::events::{AgentMode, AutonomyMode};
use crate::app::AppView;
use crate::skills::SkillMeta;
use crate::state::SettingsSection;
use crate::theme;
use crate::ui::command_palette::{SlashAction, filtered_slash_entries};
use crate::ui::icons::{self, IconName};
use crate::ui::{key_chip, specular_highlight, truncate_chars};

/// Caché de render para el popover `/`: evita recorrer y leer las skills del
/// disco en cada frame mientras el popover permanece abierto. TTL corto (1 s)
/// para que una skill recién guardada aparezca casi de inmediato.
fn cached_skills_for_ui(workspace: &Path, state_dir: &Path) -> Vec<(SkillMeta, String)> {
    type SkillsCacheEntry = (Instant, PathBuf, PathBuf, Vec<(SkillMeta, String)>);
    const TTL: Duration = Duration::from_millis(1000);
    static CACHE: OnceLock<Mutex<Option<SkillsCacheEntry>>> = OnceLock::new();
    let now = Instant::now();
    let mut guard = CACHE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some((at, cached_workspace, cached_state, entries)) = guard.as_ref()
        && cached_workspace.as_path() == workspace
        && cached_state.as_path() == state_dir
        && now.saturating_duration_since(*at) < TTL
    {
        return entries.clone();
    }
    let entries = crate::skills::load_skills(workspace, state_dir);
    *guard = Some((
        now,
        workspace.to_path_buf(),
        state_dir.to_path_buf(),
        entries.clone(),
    ));
    entries
}

/// Botón fantasma de la barra inferior del composer (sin caja ni borde).
fn ghost_control(id: &'static str, content: impl IntoElement) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(5.))
        .h(px(26.))
        .px(px(7.))
        .rounded(px(7.))
        .cursor_pointer()
        .hover(|s| s.bg(theme::hover_row()))
        .child(content)
}

pub fn render(view: &AppView, cx: &mut Context<AppView>) -> AnyElement {
    let state = &view.state;
    let busy = state.busy;
    let plan = state.agent_mode == AgentMode::Plan;
    let accent = theme::mode_accent(plan);
    let mode = state.mode;
    let model_label = state.current_model_label();
    let model_has_key = state
        .current_model()
        .map(|m| state.model_has_key(m))
        .unwrap_or(false);
    let has_active = state.has_active_model();
    let current_active = state.current_model_is_active();
    let discovering = state
        .discovery
        .values()
        .any(|s| matches!(s, crate::state::ProviderDiscoveryStatus::Loading));
    let focused = view.input_focused;
    let has_text = !view.input.read(cx).value().trim().is_empty();
    let has_attachments = !state.pending_attachments.is_empty();
    let can_send = has_text || has_attachments;
    let border_color = if focused || busy {
        theme::mode_focus_border(plan)
    } else {
        theme::border()
    };

    // Pegar (Ctrl+V) imágenes o archivos multimedia copiados los añade como
    // adjuntos pendientes; el texto normal sigue el flujo estándar del Textarea.
    let weak_paste = view.weak_self.clone();
    let input = Textarea::new(&view.input)
        .appearance(false)
        .bordered(false)
        .w_full()
        .text_color(theme::text())
        .on_paste(move |item, _window, cx| {
            weak_paste
                .update(cx, |view: &mut AppView, cx| {
                    view.add_attachment_from_clipboard_item(item, cx)
                })
                .unwrap_or(false)
        });

    // ---------------- Popover `/` comandos y skills ----------------
    let mut slash_popover: Option<AnyElement> = None;
    if state.slash_open {
        let skills = cached_skills_for_ui(&state.workspace, &view.state_dir);
        let commands = filtered_slash_entries(&state.slash_query, &state.custom_commands, &skills);
        let selected = if commands.is_empty() {
            0
        } else {
            state.slash_index.min(commands.len() - 1)
        };
        let mut pop = div()
            .id("composer-slash-popover")
            .flex()
            .flex_col()
            .gap(px(2.))
            .mb(px(8.))
            .p(px(6.))
            .max_h(px(340.))
            .overflow_y_scroll()
            .bg(theme::modal())
            .rounded(theme::RADIUS_SM)
            .shadow(theme::card_shadow())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .px(px(8.))
                    .py(px(4.))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.))
                            .child(icons::icon(IconName::Command, 12.0, accent))
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(theme::text_muted())
                                    .whitespace_nowrap()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .child(if state.slash_query.is_empty() {
                                        "Comandos".to_string()
                                    } else {
                                        format!("/{}", truncate_chars(&state.slash_query, 24))
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(11.))
                            .text_color(theme::text_dim())
                            .whitespace_nowrap()
                            .child("↑↓ · Enter/Tab · Esc"),
                    ),
            );
        if commands.is_empty() {
            pop = pop.child(
                div()
                    .px(px(8.))
                    .py(px(10.))
                    .text_size(px(12.))
                    .text_color(theme::text_faint())
                    .child("Sin comandos coincidentes"),
            );
        }
        for (idx, entry) in commands.iter().take(12).enumerate() {
            let active = idx == selected;
            let is_skill = matches!(&entry.action, SlashAction::Skill(_));
            // Personalizados y skills muestran su descripción bajo la etiqueta;
            // los integrados usan la pista corta del catálogo.
            let description = if is_skill || matches!(&entry.action, SlashAction::Custom(_)) {
                entry.description.trim().to_string()
            } else {
                String::new()
            };
            // La pista de una skill puede incluir `when_to_use` largo: se recorta
            // para que el chip no desplace la fila.
            let hint = if is_skill {
                truncate_chars(&entry.hint, 36)
            } else {
                entry.hint.clone()
            };
            pop = pop.child(
                div()
                    .id(SharedString::from(format!("slash-row-{idx}")))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(10.))
                    .px(px(8.))
                    .py(px(6.))
                    .rounded(px(8.))
                    .bg(if active {
                        theme::mode_selected_row(plan)
                    } else {
                        gpui::rgba(0x00000000)
                    })
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::hover_row()))
                    .on_click(
                        cx.listener(move |this: &mut AppView, _: &ClickEvent, window, cx| {
                            this.accept_slash_index(idx, window, cx);
                        }),
                    )
                    .child(icons::icon(
                        entry.icon,
                        14.0,
                        if active { accent } else { theme::text_muted() },
                    ))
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
                                    .child(entry.label.clone()),
                            )
                            .when(!description.is_empty(), |el| {
                                el.child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(theme::text_faint())
                                        .whitespace_nowrap()
                                        .overflow_hidden()
                                        .text_ellipsis()
                                        .child(truncate_chars(&description, 96)),
                                )
                            }),
                    )
                    .when(!hint.is_empty(), |el| el.child(key_chip(hint.clone()))),
            );
        }
        slash_popover = Some(pop.into_any_element());
    }

    // ---------------- Popover `@` menciones ----------------
    let mut mention_popover: Option<AnyElement> = None;
    if state.mention_open {
        let mut pop = div()
            .id("composer-mention-popover")
            .flex()
            .flex_col()
            .gap(px(2.))
            .mb(px(8.))
            .p(px(6.))
            .bg(theme::modal())
            .rounded(theme::RADIUS_SM)
            .shadow(theme::card_shadow())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .px(px(8.))
                    .py(px(4.))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.))
                            .flex_1()
                            .min_w_0()
                            .child(icons::icon(IconName::Search, 12.0, accent))
                            .child(
                                div()
                                    .min_w_0()
                                    .text_size(px(11.5))
                                    .text_color(theme::text_muted())
                                    .whitespace_nowrap()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .child(format!(
                                        "@ archivos del workspace · bfd{}",
                                        if state.mention_query.is_empty() {
                                            String::new()
                                        } else {
                                            format!(
                                                " · \"{}\"",
                                                truncate_chars(&state.mention_query, 28)
                                            )
                                        }
                                    )),
                            ),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(11.))
                            .text_color(theme::text_dim())
                            .whitespace_nowrap()
                            .child("↑↓ · Enter/Tab · Esc"),
                    ),
            );
        if state.mention_loading && state.mention_suggestions.is_empty() {
            pop = pop.child(
                div()
                    .px(px(8.))
                    .py(px(10.))
                    .text_size(px(12.))
                    .text_color(theme::text_faint())
                    .child("Buscando con bfd…"),
            );
        } else if state.mention_suggestions.is_empty() {
            pop = pop.child(
                div()
                    .px(px(8.))
                    .py(px(10.))
                    .text_size(px(12.))
                    .text_color(theme::text_faint())
                    .child("Sin coincidencias en el workspace"),
            );
        }
        let total = state.mention_suggestions.len();
        for (idx, path) in state.mention_suggestions.iter().take(8).enumerate() {
            let selected = idx == state.mention_index.min(total.saturating_sub(1));
            let p = path.clone();
            pop = pop.child(
                div()
                    .id(SharedString::from(format!("mention-row-{idx}")))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .h(px(30.))
                    .px(px(8.))
                    .rounded(px(8.))
                    .bg(if selected {
                        theme::mode_selected_row(plan)
                    } else {
                        gpui::rgba(0x00000000)
                    })
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::hover_row()))
                    .on_click(
                        cx.listener(move |this: &mut AppView, _: &ClickEvent, window, cx| {
                            this.accept_mention_index(idx, window, cx);
                        }),
                    )
                    .child(icons::icon(
                        IconName::File,
                        12.0,
                        if selected {
                            accent
                        } else {
                            theme::text_faint()
                        },
                    ))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(12.))
                            .font_family("Consolas")
                            .text_color(if selected {
                                theme::text()
                            } else {
                                theme::text_muted()
                            })
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .text_ellipsis()
                            .child(p),
                    ),
            );
        }
        if total > 8 {
            pop = pop.child(
                div()
                    .px(px(8.))
                    .py(px(3.))
                    .text_size(px(11.))
                    .text_color(theme::text_dim())
                    .child(format!("… y {} archivo(s) más", total - 8)),
            );
        }
        mention_popover = Some(pop.into_any_element());
    }

    // ---------------- Adjuntos pendientes (chips glass) ----------------
    let attachments_row: Option<AnyElement> = if state.pending_attachments.is_empty() {
        None
    } else {
        let mut row = div()
            .id("composer-attachments")
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(6.))
            .w_full()
            .px(px(4.))
            .pb(px(6.))
            .pt(px(2.));
        for (idx, attachment) in state.pending_attachments.iter().enumerate() {
            let is_video = attachment.is_video();
            let icon = if is_video {
                IconName::Video
            } else {
                IconName::Image
            };
            let name = truncate_chars(&attachment.name, 30);
            let size = crate::ui::format_bytes(attachment.size_bytes as usize);
            let kind_label = if is_video { "vídeo" } else { "imagen" };
            row = row.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.))
                    .px(px(8.))
                    .py(px(4.))
                    .rounded(px(8.))
                    .bg(theme::code_bg())
                    .border_1()
                    .border_color(theme::border())
                    .child(icons::icon(icon, 12.0, theme::text_muted()))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(theme::text())
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .text_ellipsis()
                            .child(name),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(theme::text_faint())
                            .whitespace_nowrap()
                            .child(format!("{size} · {kind_label}")),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!(
                                "composer-attachment-remove-{idx}"
                            )))
                            .flex()
                            .items_center()
                            .justify_center()
                            .w(px(16.))
                            .h(px(16.))
                            .rounded(px(5.))
                            .cursor_pointer()
                            .hover(|s| s.bg(theme::hover_row()))
                            .on_click(cx.listener(
                                move |this: &mut AppView, _: &ClickEvent, _window, cx| {
                                    this.remove_pending_attachment(idx, cx);
                                },
                            ))
                            .child(icons::icon(IconName::Close, 10.0, theme::text_dim())),
                    ),
            );
        }
        Some(row.into_any_element())
    };

    // ---------------- Barra inferior fantasma ----------------
    let model_tint = if !current_active || !model_has_key {
        theme::warning()
    } else {
        theme::text_muted()
    };
    let model_dot_color = if !current_active {
        theme::warning()
    } else {
        theme::success()
    };
    let model_text = if !current_active {
        if discovering {
            "Descubriendo modelos…".to_string()
        } else {
            "Sin proveedor activo".to_string()
        }
    } else {
        truncate_chars(&model_label, 28)
    };

    let model_control = ghost_control(
        "composer-model-pill",
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.))
            .child(
                div()
                    .w(px(5.))
                    .h(px(5.))
                    .rounded(px(999.))
                    .bg(model_dot_color),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(model_tint)
                    .child(model_text),
            )
            .child(icons::icon(IconName::ChevronDown, 11.0, theme::text_dim())),
    )
    .on_click(
        cx.listener(|this: &mut AppView, _: &ClickEvent, window, cx| {
            this.toggle_model_menu(window, cx);
            cx.notify();
        }),
    );

    // Razonamiento accesible junto al modelo activo (solo si el modelo lo admite):
    // chip con el estado actual que abre el menú rápido. Kitsune Power usa el
    // interruptor Thinking On/Off; el resto, niveles de esfuerzo.
    let reasoning_control = state
        .current_model()
        .filter(|model| model.supports_reasoning())
        .map(|model| {
            let active = crate::state::reasoning_effort_for_model(model, &state.reasoning_effort);
            let label = crate::state::reasoning_effort_label(&active);
            let prefix = if model.reasoning_is_toggle() {
                "Thinking"
            } else {
                "Razonamiento"
            };
            ghost_control(
                "composer-reasoning-pill",
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.))
                    .child(icons::icon(IconName::Sparkles, 12.0, theme::text_muted()))
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(theme::text_muted())
                            .whitespace_nowrap()
                            .child(format!("{prefix}: {label}")),
                    )
                    .child(icons::icon(IconName::ChevronDown, 11.0, theme::text_dim())),
            )
            .on_click(
                cx.listener(|this: &mut AppView, _: &ClickEvent, window, cx| {
                    this.toggle_reasoning_menu(window, cx);
                }),
            )
        });

    // La autonomía ya vive en su propio control (justo a la derecha), así que
    // el chip de modo solo muestra PLAN/BUILD + el atajo Tab.
    let mode_title = format!("{} · Tab", state.agent_mode.label());
    let mode_control = ghost_control(
        "composer-agent-mode-pill",
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(5.))
            .child(icons::icon(
                if plan {
                    IconName::ListPlan
                } else {
                    IconName::Zap
                },
                12.0,
                accent,
            ))
            .child(
                div()
                    .text_size(px(12.))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(accent)
                    .child(mode_title),
            )
            .child(icons::icon(IconName::ChevronDown, 11.0, theme::text_dim())),
    )
    .on_click(
        cx.listener(|this: &mut AppView, _: &ClickEvent, _window, cx| {
            this.toggle_agent_mode(cx);
            cx.notify();
        }),
    );

    let autonomy_tint = match mode {
        AutonomyMode::AutoApprove => theme::success(),
        AutonomyMode::Ask => theme::warning(),
    };
    let autonomy_control = ghost_control(
        "composer-mode-pill",
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(5.))
            .child(
                div()
                    .w(px(5.))
                    .h(px(5.))
                    .rounded(px(999.))
                    .bg(autonomy_tint),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(autonomy_tint)
                    .child(mode.label()),
            ),
    )
    .on_click(
        cx.listener(|this: &mut AppView, _: &ClickEvent, _window, cx| {
            this.toggle_mode(cx);
            cx.notify();
        }),
    );

    let plus_control = ghost_control(
        "composer-plus",
        div()
            .flex()
            .items_center()
            .justify_center()
            .child(icons::icon(IconName::Plus, 14.0, theme::text_muted())),
    )
    .on_click(
        cx.listener(|this: &mut AppView, _: &ClickEvent, window, cx| {
            this.insert_mention_trigger(window, cx);
        }),
    );

    // Adjuntar imagen/vídeo: atenuado si el modelo activo no admite visión,
    // pero clicable para mostrar el aviso correspondiente.
    let vision_ok = state
        .current_model()
        .map(|model| model.supports_vision())
        .unwrap_or(false);
    let attach_tint = if vision_ok {
        theme::text_muted()
    } else {
        theme::text_dim()
    };
    let attach_control = ghost_control(
        "composer-attach",
        div()
            .flex()
            .items_center()
            .justify_center()
            .child(icons::icon(IconName::Image, 14.0, attach_tint)),
    )
    .on_click(
        cx.listener(|this: &mut AppView, _: &ClickEvent, window, cx| {
            this.attach_media_file(window, cx);
        }),
    );

    // Anillo de contexto (sustituye al antiguo botón de compactar): muestra uso
    // de contexto + coste de sesión y abre/cierra el panel de contexto.
    let context_ring_control = ghost_control(
        "composer-context-ring",
        div()
            .flex()
            .items_center()
            .justify_center()
            .child(crate::ui::context_panel::topbar_ring(state, plan)),
    )
    .when(state.context_panel_open, |el| el.bg(theme::selected_row()))
    .on_click(
        cx.listener(|this: &mut AppView, _: &ClickEvent, _window, cx| {
            this.toggle_context_panel(cx);
        }),
    );

    let send_button: AnyElement = if busy {
        div()
            .id("composer-stop")
            .flex()
            .items_center()
            .justify_center()
            .w(px(28.))
            .h(px(28.))
            .rounded(px(9.))
            .bg(theme::danger_bg())
            .border_1()
            .border_color(theme::danger())
            .cursor_pointer()
            .hover(|s| s.bg(theme::approval_bg()))
            .on_click(
                cx.listener(|this: &mut AppView, _: &ClickEvent, _window, cx| {
                    this.stop(cx);
                }),
            )
            .child(icons::icon(IconName::Stop, 12.0, theme::danger()))
            .into_any_element()
    } else if !can_send {
        // Sin texto ni adjuntos no hay nada que enviar: botón realmente deshabilitado
        // (sin listener ni cursor de clic), atenuado y oculto al hit-test.
        div()
            .id("composer-send")
            .occlude()
            .flex()
            .items_center()
            .justify_center()
            .w(px(28.))
            .h(px(28.))
            .rounded(px(9.))
            .bg(gpui::rgba(0xFFFFFF08))
            .child(icons::icon(IconName::ArrowUp, 14.0, theme::text_dim()))
            .into_any_element()
    } else {
        div()
            .id("composer-send")
            .flex()
            .items_center()
            .justify_center()
            .w(px(28.))
            .h(px(28.))
            .rounded(px(9.))
            .bg(if plan {
                theme::plan_soft()
            } else {
                theme::fire_soft()
            })
            .border_1()
            .border_color(if plan {
                theme::plan_border()
            } else {
                theme::fire_border()
            })
            .cursor_pointer()
            .hover(|s| {
                s.bg(if plan {
                    theme::plan_hover()
                } else {
                    theme::fire_hover()
                })
                .border_color(accent)
            })
            .on_click(
                cx.listener(|this: &mut AppView, _: &ClickEvent, window, cx| {
                    this.submit(window, cx);
                }),
            )
            .child(icons::icon(IconName::ArrowUp, 14.0, accent))
            .into_any_element()
    };

    // La barra inferior hace wrap en ventanas estrechas (p. ej. Inspector
    // abierto a 960px) para que ningún control quede recortado por la tarjeta.
    let mut footer = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap_x(px(2.))
        .gap_y(px(4.))
        .pt(px(6.))
        .child(plus_control)
        .child(attach_control)
        .child(mode_control)
        .child(model_control);
    if let Some(reasoning) = reasoning_control {
        footer = footer.child(reasoning);
    }
    let footer = footer
        .child(autonomy_control)
        .child(div().flex_1().min_w(px(6.)))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_x(px(2.))
                .flex_none()
                .child(context_ring_control)
                .child(send_button),
        );

    // ---------------- Tarjeta glass ----------------
    let mut card = div()
        .relative()
        .w_full()
        .flex()
        .flex_col()
        .p(px(10.))
        .pl(px(12.))
        .rounded(theme::RADIUS_CARD)
        .bg(theme::card())
        .border_1()
        .border_color(border_color)
        .shadow(theme::card_shadow())
        .overflow_hidden()
        // Acento lateral izquierdo de 2px según el modo agéntico.
        .child(
            div()
                .absolute()
                .top(px(12.))
                .bottom(px(12.))
                .left_0()
                .w(px(2.))
                .rounded(px(999.))
                .bg(accent),
        )
        .child(specular_highlight());

    if let Some(pop) = slash_popover {
        card = card.child(pop);
    }
    if let Some(pop) = mention_popover {
        card = card.child(pop);
    }
    if let Some(row) = attachments_row {
        card = card.child(row);
    }
    card = card
        .child(div().min_h(px(52.)).px(px(4.)).pt(px(2.)).child(input))
        .child(
            div()
                .h(px(1.))
                .w_full()
                .bg(gpui::rgba(0xFFFFFF0A))
                .my(px(4.)),
        )
        .child(footer);

    // ---------------- Popover de modelo (glass, dentro de la tarjeta) ----------------
    if state.model_menu_open {
        let query = state.model_query.trim().to_string();
        let groups = state.model_groups_filtered(&query);
        let loading = discovering;
        let refresh_label = if loading {
            "Actualizando…"
        } else {
            "Actualizar modelos"
        };
        let mut menu = div()
            .id("composer-model-menu")
            .flex()
            .flex_col()
            .gap(px(2.))
            .mt(px(6.))
            .pt(px(6.))
            .border_t_1()
            .border_color(gpui::rgba(0xFFFFFF0A))
            .max_h(px(280.))
            .overflow_y_scroll()
            .child(
                // Buscador well de modelos/proveedores activos.
                div().w_full().px(px(6.)).pb(px(4.)).child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .w_full()
                        .px(px(8.))
                        .py(px(6.))
                        .rounded(px(9.))
                        .bg(theme::code_bg())
                        .child(icons::icon(IconName::Search, 13.0, theme::text_dim()))
                        .child(
                            div().flex_1().min_w_0().child(
                                Input::new(&view.composer_model_search)
                                    .appearance(false)
                                    .bordered(false)
                                    .w_full(),
                            ),
                        ),
                ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .px(px(8.))
                    .pb(px(4.))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.))
                            .child(icons::icon(IconName::Bot, 12.0, accent))
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(theme::text_muted())
                                    .child("Modelo y proveedor · API activa"),
                            ),
                    )
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                div()
                                    .id("composer-model-refresh")
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(4.))
                                    .px(px(6.))
                                    .py(px(3.))
                                    .rounded(px(6.))
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme::hover_row()))
                                    .on_click(cx.listener(
                                        move |this: &mut AppView, _: &ClickEvent, _window, cx| {
                                            if !loading {
                                                this.refresh_models(cx);
                                            }
                                        },
                                    ))
                                    .child(icons::icon(IconName::Refresh, 11.0, theme::text_dim()))
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .text_color(theme::text_dim())
                                            .whitespace_nowrap()
                                            .child(refresh_label),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(theme::text_dim())
                                    .whitespace_nowrap()
                                    .child("Enter elige · Esc cierra"),
                            ),
                    ),
            );
        if !has_active {
            let any_failed = state
                .discovery
                .values()
                .any(|s| matches!(s, crate::state::ProviderDiscoveryStatus::Error(_)));
            let empty_message = if loading {
                "Descubriendo modelos de los proveedores conectados…".to_string()
            } else if any_failed {
                "No se pudieron obtener modelos de los proveedores configurados. Revisa tus API keys o pulsa «Actualizar modelos».".to_string()
            } else if !state.disabled_providers.is_empty() {
                "No hay proveedores activos: los proveedores desactivados se ignoran hasta que pulses Reconectar en Ajustes (Ctrl+,) → Proveedores.".to_string()
            } else {
                "No hay proveedores con API activa. Añade una API key en Ajustes (Ctrl+,) → Proveedores.".to_string()
            };
            menu = menu.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .px(px(8.))
                    .py(px(6.))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(theme::text_faint())
                            .whitespace_normal()
                            .child(empty_message),
                    )
                    .child(
                        div().flex().flex_row().child(
                            div()
                                .id("model-menu-open-providers")
                                .px(px(9.))
                                .py(px(5.))
                                .rounded(px(8.))
                                .text_size(px(11.5))
                                .text_color(accent)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme::hover_row()))
                                .on_click(cx.listener(
                                    |this: &mut AppView, _: &ClickEvent, window, cx| {
                                        this.open_settings(window, cx);
                                        this.select_settings_section(
                                            SettingsSection::Providers,
                                            window,
                                            cx,
                                        );
                                    },
                                ))
                                .child("Abrir Proveedores"),
                        ),
                    ),
            );
        } else if groups.is_empty() {
            menu = menu.child(
                div()
                    .px(px(8.))
                    .py(px(6.))
                    .text_size(px(11.5))
                    .text_color(theme::text_faint())
                    .whitespace_normal()
                    .child(format!(
                        "Sin resultados para «{}».",
                        truncate_chars(&query, 28)
                    )),
            );
        } else {
            for (g_idx, (provider, models)) in groups.iter().enumerate() {
                menu = menu.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .px(px(8.))
                        .pt(px(6.))
                        .pb(px(2.))
                        .child(
                            div()
                                .min_w_0()
                                .text_size(px(10.5))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme::text_faint())
                                .whitespace_nowrap()
                                .overflow_hidden()
                                .text_ellipsis()
                                .child(provider.clone()),
                        )
                        .child(
                            div()
                                .flex_none()
                                .text_size(px(10.5))
                                .font_family("Consolas")
                                .text_color(theme::text_dim())
                                .child(format!("{}", models.len())),
                        ),
                );
                for (m_idx, model) in models.iter().enumerate() {
                    let selected = model.id == state.model_id;
                    let id = model.id.clone();
                    let is_flagship = model.is_local();
                    // Todos los modelos mostrados pertenecen a proveedores con API activa.
                    let key_text = if is_flagship {
                        "INSIGNIA · GRATIS".to_string()
                    } else {
                        format!("{} ✓", model.key_env)
                    };
                    let window_text = if model.context_window == 0 {
                        "capacidad desconocida".to_string()
                    } else {
                        format!("ventana {}", crate::ui::format_tokens(model.context_window))
                    };
                    let subtitle = if is_flagship {
                        format!("{window_text} · local · Thinking On/Off · sin API key")
                    } else {
                        format!(
                            "{window_text} · ${:.2}/${:.2} por 1M",
                            model.input_per_m, model.output_per_m
                        )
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
                    let capabilities_text = capability_labels.join(" · ");
                    menu = menu.child(
                        div()
                            .id(SharedString::from(format!("model-option-{g_idx}-{m_idx}")))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(10.))
                            .px(px(8.))
                            .py(px(6.))
                            .rounded(px(8.))
                            .cursor_pointer()
                            .bg(if selected {
                                theme::selected_row()
                            } else {
                                gpui::rgba(0x00000000)
                            })
                            .hover(|s| s.bg(theme::hover_row()))
                            .on_click(cx.listener(
                                move |this: &mut AppView, _: &ClickEvent, window, cx| {
                                    this.choose_model(&id, window, cx);
                                },
                            ))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .flex_1()
                                    .gap(px(1.))
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_size(px(12.5))
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(if selected {
                                                theme::text()
                                            } else {
                                                theme::text_muted()
                                            })
                                            .whitespace_nowrap()
                                            .overflow_hidden()
                                            .text_ellipsis()
                                            .child(if is_flagship {
                                                format!("★ {} · Kitsune Power", model.display)
                                            } else {
                                                model.display.clone()
                                            }),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .text_color(theme::text_dim())
                                            .whitespace_nowrap()
                                            .overflow_hidden()
                                            .text_ellipsis()
                                            .child(subtitle),
                                    )
                                    .when(!capabilities_text.is_empty(), |el| {
                                        el.child(
                                            div()
                                                .text_size(px(10.5))
                                                .text_color(theme::text_faint())
                                                .whitespace_nowrap()
                                                .overflow_hidden()
                                                .text_ellipsis()
                                                .child(capabilities_text.clone()),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .text_size(px(10.5))
                                    .font_weight(if is_flagship {
                                        gpui::FontWeight::SEMIBOLD
                                    } else {
                                        gpui::FontWeight::NORMAL
                                    })
                                    .text_color(if is_flagship {
                                        accent
                                    } else {
                                        theme::success()
                                    })
                                    .whitespace_nowrap()
                                    .child(key_text),
                            ),
                    );
                }
            }
        }
        // Pie del popover: capacidades del modelo activo y selector de esfuerzo
        // de razonamiento (si el modelo lo admite).
        if let Some(current) = state.current_model() {
            let mut footer_block = div()
                .flex()
                .flex_col()
                .gap(px(6.))
                .w_full()
                .mt(px(4.))
                .pt(px(6.))
                .px(px(8.))
                .border_t_1()
                .border_color(gpui::rgba(0xFFFFFF0A));
            let context_text = if current.context_window == 0 {
                "desconocida".to_string()
            } else {
                crate::ui::format_tokens(current.context_window)
            };
            let summary = format!(
                "Contexto {} · Razonamiento {} · Visión {} · Vídeo {} · Herramientas {}",
                context_text,
                if current.supports_reasoning() {
                    "✓"
                } else {
                    "—"
                },
                if current.supports_vision() {
                    "✓"
                } else {
                    "—"
                },
                if current.supports_video() {
                    "✓"
                } else {
                    "—"
                },
                if current.supports_tools() {
                    "✓"
                } else {
                    "—"
                },
            );
            footer_block = footer_block.child(
                div()
                    .text_size(px(10.5))
                    .text_color(theme::text_faint())
                    .whitespace_normal()
                    .line_height(px(15.))
                    .child(summary),
            );
            if current.supports_reasoning() {
                let reasoning_title = if current.reasoning_is_toggle() {
                    "Thinking"
                } else {
                    "Razonamiento"
                };
                let mut row = div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(4.))
                    .child(
                        div()
                            .text_size(px(11.))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme::text_muted())
                            .whitespace_nowrap()
                            .child(reasoning_title),
                    );
                let active =
                    crate::state::reasoning_effort_for_model(current, &state.reasoning_effort);
                let efforts = current.reasoning_options();
                for effort in efforts {
                    let is_active = active == effort;
                    let key = effort.clone();
                    row = row.child(
                        div()
                            .id(SharedString::from(format!(
                                "composer-reasoning-effort-{effort}"
                            )))
                            .px(px(7.))
                            .py(px(3.))
                            .rounded(px(6.))
                            .bg(if is_active {
                                theme::mode_selected_row(plan)
                            } else {
                                gpui::rgba(0xFFFFFF07)
                            })
                            .border_1()
                            .border_color(if is_active { accent } else { theme::border() })
                            .text_size(px(10.5))
                            .font_weight(if is_active {
                                gpui::FontWeight::SEMIBOLD
                            } else {
                                gpui::FontWeight::NORMAL
                            })
                            .text_color(if is_active {
                                accent
                            } else {
                                theme::text_muted()
                            })
                            .whitespace_nowrap()
                            .cursor_pointer()
                            .hover(|s| s.bg(theme::hover_row()))
                            .on_click(cx.listener(
                                move |this: &mut AppView, _: &ClickEvent, _window, cx| {
                                    this.set_reasoning_effort(&key, cx);
                                },
                            ))
                            .child(crate::state::reasoning_effort_label(&effort)),
                    );
                }
                footer_block = footer_block.child(row);
            } else {
                footer_block = footer_block.child(
                    div()
                        .text_size(px(10.5))
                        .text_color(theme::text_dim())
                        .child("Este modelo no admite razonamiento"),
                );
            }
            menu = menu.child(footer_block);
        }
        card = card.child(menu);
    }

    // ---------------- Menú rápido de razonamiento (junto al modelo) ----------------
    if state.reasoning_menu_open
        && let Some(current) = state
            .current_model()
            .filter(|model| model.supports_reasoning())
    {
        let reasoning_title = if current.reasoning_is_toggle() {
            "Thinking"
        } else {
            "Razonamiento"
        };
        let active = crate::state::reasoning_effort_for_model(current, &state.reasoning_effort);
        let efforts = current.reasoning_options();
        let mut chips = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(4.));
        for effort in efforts {
            let is_active = active == effort;
            let key = effort.clone();
            chips = chips.child(
                div()
                    .id(SharedString::from(format!(
                        "composer-reasoning-option-{effort}"
                    )))
                    .px(px(9.))
                    .py(px(4.))
                    .rounded(px(7.))
                    .bg(if is_active {
                        theme::mode_selected_row(plan)
                    } else {
                        gpui::rgba(0xFFFFFF07)
                    })
                    .border_1()
                    .border_color(if is_active { accent } else { theme::border() })
                    .text_size(px(11.5))
                    .font_weight(if is_active {
                        gpui::FontWeight::SEMIBOLD
                    } else {
                        gpui::FontWeight::NORMAL
                    })
                    .text_color(if is_active {
                        accent
                    } else {
                        theme::text_muted()
                    })
                    .whitespace_nowrap()
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::hover_row()))
                    .on_click(cx.listener(
                        move |this: &mut AppView, _: &ClickEvent, _window, cx| {
                            this.set_reasoning_effort(&key, cx);
                        },
                    ))
                    .child(crate::state::reasoning_effort_label(&effort)),
            );
        }
        let menu = div()
            .id("composer-reasoning-menu")
            .flex()
            .flex_col()
            .gap(px(7.))
            .w_full()
            .mt(px(4.))
            .pt(px(7.))
            .px(px(10.))
            .pb(px(5.))
            .border_t_1()
            .border_color(gpui::rgba(0xFFFFFF0A))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .w_full()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(5.))
                            .child(icons::icon(IconName::Sparkles, 12.0, accent))
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme::text_muted())
                                    .whitespace_nowrap()
                                    .child(reasoning_title),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(theme::text_faint())
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .text_ellipsis()
                            .child(format!(
                                "{} · actual: {}",
                                truncate_chars(&current.display, 34),
                                crate::state::reasoning_effort_label(&active)
                            )),
                    ),
            )
            .child(chips);
        card = card.child(menu);
    }

    card.key_context("KitsuneComposer").into_any_element()
}
