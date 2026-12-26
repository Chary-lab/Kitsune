//! Guía de configuración inicial ("Guía de configuración"): asistente de 4
//! pasos en tarjeta glass centrada sobre el lienzo ahumado. Aparece en el
//! primer arranque (o con preferencias antiguas sin `onboarding_completed`) y
//! puede reabrirse desde Ajustes → Apariencia.
//!
//! Pasos: Bienvenida · Workspace · Proveedor/API key · Permisos y cierre.

use gpui::{
    AnyElement, ClickEvent, Context, IntoElement, ParentElement, Rgba, SharedString, Styled,
    Window, div, prelude::*, px, relative, rgba,
};

use crate::agent::events::{AutonomyMode, CredentialSource, credential_connection_ex};
use crate::agent::models::ModelSpec;
use crate::app::AppView;
use crate::state::ProviderDiscoveryStatus;
use crate::theme;
use crate::ui::icons::{self, IconName};
use crate::ui::{format_tokens, input_well, key_chip, specular_highlight};

const LAST_STEP: u8 = 3;

/// Renderiza el asistente de configuración inicial en el área central.
pub fn render(view: &AppView, cx: &mut Context<AppView>) -> AnyElement {
    let state = &view.state;
    let step = state.onboarding_step.min(LAST_STEP);
    let plan = state.agent_mode.is_plan();
    let accent = theme::mode_accent(plan);

    // ---------- Cabecera: mascota + wordmark + indicador de paso ----------
    let mut dots = div().flex().flex_row().items_center().gap(px(5.));
    for idx in 0..=LAST_STEP {
        let active = idx == step;
        let done = idx < step;
        let color = if active {
            accent
        } else if done {
            theme::text_muted()
        } else {
            theme::text_dim()
        };
        dots = dots.child(
            div()
                .w(if active { px(16.) } else { px(6.) })
                .h(px(6.))
                .rounded(px(999.))
                .bg(color),
        );
    }

    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(12.))
        .w_full()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(12.))
                .min_w_0()
                .child(crate::ui::fox_logo::render(56.0))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(1.))
                        .min_w_0()
                        .child(
                            div()
                                .text_size(px(11.))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme::text_faint())
                                .whitespace_nowrap()
                                .child("Guía de configuración"),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_baseline()
                                .text_size(px(26.))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .child(div().text_color(theme::text_faint()).child("kits"))
                                .child(div().text_color(theme::text()).child("une")),
                        ),
                ),
        )
        .child(
            div()
                .flex()
                .flex_none()
                .flex_col()
                .items_end()
                .gap(px(5.))
                .child(dots)
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(theme::text_faint())
                        .whitespace_nowrap()
                        .child(format!("Paso {} de 4", step + 1)),
                ),
        );

    // ---------- Cuerpo del paso activo ----------
    let body: AnyElement = match step {
        0 => step_welcome(),
        1 => step_workspace(view, cx),
        2 => step_provider(view, cx),
        _ => step_permissions(view, cx),
    };

    // ---------- Navegación inferior ----------
    let mut nav_left = div().flex().flex_row().items_center().gap(px(4.));
    if step > 0 {
        nav_left = nav_left.child(text_button(
            "onboarding-back",
            "Atrás",
            cx,
            |this, _window, cx| this.onboarding_back(cx),
        ));
    }
    nav_left = nav_left.child(text_button(
        "onboarding-skip",
        "Omitir guía",
        cx,
        |this, _window, cx| this.onboarding_skip(cx),
    ));
    let nav_right = if step >= LAST_STEP {
        primary_button(
            "onboarding-next",
            "Empezar a usar Kitsune",
            IconName::Check,
            cx,
            |this, _window, cx| this.onboarding_finish(cx),
        )
    } else {
        primary_button(
            "onboarding-next",
            "Siguiente",
            IconName::ArrowRight,
            cx,
            |this, _window, cx| this.onboarding_next(cx),
        )
    };
    let footer = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.))
        .w_full()
        .child(nav_left)
        .child(nav_right);

    // ---------- Tarjeta glass centrada (cabecera/pie fijos, cuerpo con scroll) ----------
    // El cuerpo del paso desplaza su propio contenido: antes la tarjeta tenía
    // `overflow_hidden` sin scroll y todo lo que excedía la ventana (salud de
    // modelos, lista de modelos que funcionan, razonamiento…) quedaba cortado.
    // Id por paso: cada paso arranca con el scroll arriba del todo.
    let body_scroll = div()
        .id(SharedString::from(format!("config-guide-body-{step}")))
        .w_full()
        .flex_1()
        .min_h(px(0.))
        .overflow_y_scroll()
        .child(body);

    let card = div()
        .relative()
        .w_full()
        .max_w(px(700.))
        .max_h(relative(0.94))
        .flex()
        .flex_col()
        .gap(px(14.))
        .p(px(24.))
        .rounded(theme::RADIUS_CARD)
        .bg(theme::card())
        .border_1()
        .border_color(theme::border_strong())
        .shadow(theme::modal_shadow())
        .overflow_hidden()
        .child(specular_highlight())
        .child(header)
        .child(div().w_full().h(px(1.)).bg(theme::border()))
        .child(body_scroll)
        .child(div().w_full().h(px(1.)).bg(theme::border()))
        .child(footer);

    // ---------- Fondo: lienzo ahumado con halos tenues ----------
    div()
        .size_full()
        .relative()
        .overflow_hidden()
        .child(
            div()
                .absolute()
                .top(px(-180.))
                .left(px(-120.))
                .w(px(460.))
                .h(px(460.))
                .rounded(px(999.))
                .bg(rgba(0xFF365E0B)),
        )
        .child(
            div()
                .absolute()
                .bottom(px(-200.))
                .right(px(-100.))
                .w(px(480.))
                .h(px(480.))
                .rounded(px(999.))
                .bg(rgba(0x8B93FF0A)),
        )
        .child(
            div()
                .size_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .px(px(24.))
                .py(px(18.))
                .child(card),
        )
        .into_any_element()
}

// ===========================================================================
// Paso 0 — Bienvenida
// ===========================================================================

fn step_welcome() -> AnyElement {
    let items: [(&str, &str, IconName, Rgba); 3] = [
        (
            "Workspace",
            "Elige la carpeta del proyecto donde trabajará Kitsune.",
            IconName::Folder,
            theme::accent(),
        ),
        (
            "Proveedor / API key",
            "Conecta un proveedor y descubre sus modelos disponibles.",
            IconName::Key,
            theme::fire(),
        ),
        (
            "Permisos",
            "Decide si Kitsune te pide aprobación antes de actuar.",
            IconName::ShieldCheck,
            theme::warning(),
        ),
    ];
    let mut chips = div().flex().flex_row().flex_wrap().gap(px(8.)).w_full();
    for (title, desc, icon, color) in items {
        chips = chips.child(
            div()
                .flex_1()
                .min_w(px(170.))
                .flex()
                .flex_col()
                .gap(px(6.))
                .px(px(12.))
                .py(px(11.))
                .rounded(px(11.))
                .bg(rgba(0xFFFFFF07))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(7.))
                        .child(icons::icon(icon, 14.0, color))
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme::text())
                                .whitespace_nowrap()
                                .child(title),
                        ),
                )
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(theme::text_faint())
                        .whitespace_normal()
                        .line_height(px(16.))
                        .child(desc),
                ),
        );
    }

    div()
        .flex()
        .flex_col()
        .gap(px(16.))
        .w_full()
        .child(step_heading(
            "Bienvenido a Kitsune",
            "Velocidad, Eficiencia y Autonomía. Tu harness nativo de agentes, local y con permisos bajo tu control; configura lo esencial en menos de un minuto.",
        ))
        .child(chips)
        .child(
            div()
                .flex()
                .flex_row()
                .items_start()
                .gap(px(7.))
                .w_full()
                .px(px(11.))
                .py(px(9.))
                .rounded(px(10.))
                .bg(theme::code_bg())
                .child(icons::icon(IconName::Info, 13.0, theme::text_faint()))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(11.5))
                        .text_color(theme::text_faint())
                        .whitespace_normal()
                        .line_height(px(17.))
                        .child(r"Tus datos globales (preferencias, sesiones, skills, comandos, memoria, propuestas, artifacts y caché de modelos) se guardan en %USERPROFILE%\.kitsune (o en la carpeta de KITSUNE_HOME si está definida). La configuración del proyecto vive en <workspace>\.kitsune. Las API keys detectadas por variables de entorno se leen en memoria y nunca se copian a disco."),
                ),
        )
        .into_any_element()
}

// ===========================================================================
// Paso 1 — Workspace
// ===========================================================================

fn step_workspace(view: &AppView, cx: &mut Context<AppView>) -> AnyElement {
    let raw = view.state.workspace.display().to_string();
    let workspace = if raw.trim().is_empty() {
        "Sin workspace seleccionado".to_string()
    } else {
        raw
    };

    div()
        .flex()
        .flex_col()
        .gap(px(16.))
        .w_full()
        .child(step_heading(
            "Elige tu workspace",
            "Es la carpeta del proyecto donde Kitsune leerá, buscará y editará archivos. Podrás cambiarla cuando quieras.",
        ))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(9.))
                .w_full()
                .px(px(12.))
                .py(px(10.))
                .rounded(px(10.))
                .bg(theme::code_bg())
                .child(icons::icon(IconName::Folder, 14.0, theme::text_muted()))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .font_family("Consolas")
                        .text_size(px(12.))
                        .text_color(theme::text())
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .text_ellipsis()
                        .child(workspace),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .flex_wrap()
                .gap(px(8.))
                .w_full()
                .child(primary_button(
                    "onboarding-workspace-browse",
                    "Elegir carpeta…",
                    IconName::Folder,
                    cx,
                    |this, window, cx| this.browse_workspace(window, cx),
                ))
                .child(text_button(
                    "onboarding-workspace-cwd",
                    "Usar carpeta actual",
                    cx,
                    |this, window, cx| this.use_current_dir_workspace(window, cx),
                )),
        )
        .child(
            div()
                .text_size(px(11.5))
                .text_color(theme::text_faint())
                .whitespace_normal()
                .line_height(px(17.))
                .child(r"Carpeta de proyectos (por defecto %USERPROFILE%\Kitsune, p. ej. C:\Users\<usuario>\Kitsune). La configuración del proyecto vive en <workspace>\.kitsune y la carpeta de instalación nunca se usa como workspace automático."),
        )
        .into_any_element()
}

// ===========================================================================
// Paso 2 — Proveedor
// ===========================================================================

fn discovery_status(status: &ProviderDiscoveryStatus) -> (String, Rgba) {
    match status {
        ProviderDiscoveryStatus::Loading => ("Descubriendo modelos…".to_string(), theme::warning()),
        ProviderDiscoveryStatus::Ready(n) => (format!("{n} modelos disponibles"), theme::success()),
        ProviderDiscoveryStatus::Error(err) => (
            format!("No se pudieron descubrir modelos: {err}"),
            theme::danger(),
        ),
    }
}

fn step_provider(view: &AppView, cx: &mut Context<AppView>) -> AnyElement {
    let state = &view.state;
    let editing = state
        .provider_editing
        .min(state.provider_keys.len().saturating_sub(1));
    let editing_env = state.provider_keys.get(editing).map(|c| c.env.clone());

    // ---------- Presets de proveedor con estado de conexión ----------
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
        let connection = credential_connection_ex(cred, disabled);
        let connected = !disabled && connection.is_some();
        let (status_label, dot_color) = if disabled {
            ("Desactivada", theme::text_dim())
        } else {
            match connection.as_ref().map(|c| c.source) {
                Some(CredentialSource::Session) => ("Conectada", theme::success()),
                Some(CredentialSource::Environment) => {
                    ("Por entorno (detectada)", theme::success())
                }
                None => ("Sin conexión", theme::text_dim()),
            }
        };
        presets = presets.child(
            div()
                .id(SharedString::from(format!("onboarding-provider-{idx}")))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(7.))
                .px(px(9.))
                .py(px(6.))
                .rounded(px(8.))
                .when(selected, |el| el.bg(theme::selected_row()))
                .cursor_pointer()
                .hover(|s| s.bg(theme::hover_row()))
                .on_click(
                    cx.listener(move |this: &mut AppView, _: &ClickEvent, window, cx| {
                        this.select_provider(idx, window, cx);
                    }),
                )
                .child(
                    div()
                        .w(px(6.))
                        .h(px(6.))
                        .flex_none()
                        .rounded(px(999.))
                        .bg(dot_color),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(1.))
                        .child(
                            div()
                                .text_size(px(12.))
                                .font_weight(if selected {
                                    gpui::FontWeight::SEMIBOLD
                                } else {
                                    gpui::FontWeight::NORMAL
                                })
                                .text_color(if selected {
                                    theme::text()
                                } else if connected {
                                    theme::text_muted()
                                } else {
                                    theme::text_faint()
                                })
                                .whitespace_nowrap()
                                .child(cred.label.clone()),
                        )
                        .child(
                            div()
                                .text_size(px(10.))
                                .text_color(if connected {
                                    theme::text_faint()
                                } else {
                                    theme::text_dim()
                                })
                                .whitespace_nowrap()
                                .child(status_label),
                        ),
                ),
        );
    }

    // ---------- Editor del proveedor seleccionado ----------
    let mut editor = div().flex().flex_col().gap(px(10.)).w_full();
    if let Some(cred) = state.provider_keys.get(editing) {
        let env = cred.env.clone();
        let label = cred.label.clone();
        let disabled = state.provider_is_disabled(&cred.env, &cred.label);
        let connection = credential_connection_ex(cred, disabled);
        let (connection_label, connection_color) = if disabled {
            ("Desactivada".to_string(), theme::warning())
        } else {
            match connection.as_ref().map(|c| c.source) {
                Some(CredentialSource::Session) => {
                    ("Conectada con key de sesión".to_string(), theme::success())
                }
                Some(CredentialSource::Environment) => {
                    (format!("Detectada por entorno ({env})"), theme::success())
                }
                None => ("Sin conexión".to_string(), theme::text_faint()),
            }
        };
        let (status_text, status_color) = match state.provider_status(&env) {
            Some(status) => discovery_status(status),
            None => (
                "Pulsa «Guardar y descubrir modelos» para consultar el catálogo.".to_string(),
                theme::text_faint(),
            ),
        };

        editor = editor
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .flex_wrap()
                    .gap(px(7.))
                    .w_full()
                    .child(icons::icon(IconName::Key, 14.0, theme::text_muted()))
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme::text())
                            .whitespace_nowrap()
                            .child(label),
                    )
                    .child(key_chip(env.clone()))
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(connection_color)
                            .whitespace_nowrap()
                            .child(connection_label),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .w_full()
                    .child(
                        div()
                            .text_size(px(11.))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme::text_muted())
                            .child("API key"),
                    )
                    .child(input_well(&view.settings_provider_key))
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(theme::text_dim())
                            .whitespace_normal()
                            .line_height(px(15.))
                            .child(format!(
                                r"Se guarda localmente en %USERPROFILE%\.kitsune\preferences.json (o KITSUNE_HOME). Si la dejas vacía se usará la variable de entorno {env} si existe."
                            )),
                    ),
            )
            // La acción principal va antes del Base URL opcional para que sea
            // visible sin desplazarse en ventanas pequeñas o sin API detectada.
            .child(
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
                    .child(div().flex_1().min_w_0().child(status_text)),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .flex_wrap()
                    .gap(px(8.))
                    .w_full()
                    .child(text_button(
                        "onboarding-provider-later",
                        "Configurar más tarde en Ajustes → Proveedores",
                        cx,
                        |this, _window, cx| this.onboarding_next(cx),
                    ))
                    .child(primary_button(
                        "onboarding-save-provider",
                        "Guardar y descubrir modelos",
                        IconName::Check,
                        cx,
                        |this, _window, cx| this.save_provider(cx),
                    )),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .w_full()
                    .child(
                        div()
                            .text_size(px(11.))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme::text_muted())
                            .child("Base URL (opcional)"),
                    )
                    .child(input_well(&view.settings_provider_base)),
            );
    }

    // ---------- Estado de descubrimiento de otros proveedores ----------
    let mut other_discovery = div().flex().flex_col().gap(px(4.)).w_full();
    let mut has_other_discovery = false;
    for cred in &state.provider_keys {
        if editing_env.as_deref() == Some(cred.env.as_str()) {
            continue;
        }
        let Some(status) = state.provider_status(&cred.env) else {
            continue;
        };
        let (text, color) = discovery_status(status);
        has_other_discovery = true;
        other_discovery = other_discovery.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .w_full()
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(theme::text_muted())
                        .whitespace_nowrap()
                        .child(cred.label.clone()),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(11.5))
                        .text_color(color)
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .text_ellipsis()
                        .child(text),
                ),
        );
    }

    // ---------- Salud de los modelos (prueba real con ping mínimo) ----------
    let probe_running = state.model_probe_running;
    let probe_total = state.model_probe_total;
    let probe_done = state.model_probe_done;
    let probe_ok = state.model_probe_ok;
    let probe_hidden = state.model_probe_hidden;
    let has_probe_result = probe_done > 0 || probe_hidden > 0;
    let visible_models = state.visible_model_count();

    let mut probe_header = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.))
        .w_full()
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(1.))
                .min_w_0()
                .child(
                    div()
                        .text_size(px(11.))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme::text_muted())
                        .whitespace_nowrap()
                        .child("Salud de los modelos"),
                )
                .child(
                    div()
                        .text_size(px(10.5))
                        .text_color(theme::text_dim())
                        .whitespace_nowrap()
                        .child(format!("{visible_models} modelo(s) visible(s) para probar")),
                ),
        );
    if probe_running {
        probe_header = probe_header.child(
            div()
                .flex_none()
                .text_size(px(11.5))
                .text_color(theme::warning())
                .whitespace_nowrap()
                .child(format!("Probando… {probe_done}/{probe_total}")),
        );
    } else if visible_models > 0 {
        probe_header = probe_header.child(text_button(
            "onboarding-probe-models",
            if has_probe_result {
                "Probar de nuevo"
            } else {
                "Probar modelos"
            },
            cx,
            |this, _window, cx| this.probe_available_models(cx),
        ));
    }

    let mut probe_block = div()
        .flex()
        .flex_col()
        .gap(px(6.))
        .w_full()
        .px(px(12.))
        .py(px(10.))
        .rounded(px(10.))
        .bg(theme::code_bg())
        .child(probe_header);

    if probe_running {
        let frac = if probe_total > 0 {
            (probe_done as f32 / probe_total as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        probe_block = probe_block.child(
            div()
                .w_full()
                .h(px(4.))
                .rounded(px(999.))
                .bg(rgba(0xFFFFFF12))
                .overflow_hidden()
                .child(
                    div()
                        .h_full()
                        .w(relative(frac))
                        .rounded(px(999.))
                        .bg(theme::fire()),
                ),
        );
    } else if has_probe_result {
        let result_color = if probe_hidden > 0 || probe_ok < probe_total {
            theme::warning()
        } else {
            theme::success()
        };
        let mut result = div().flex().flex_col().gap(px(2.)).w_full().child(
            div()
                .text_size(px(11.5))
                .text_color(result_color)
                .whitespace_normal()
                .child(format!(
                    "Prueba: {probe_ok}/{probe_total} respondieron · {probe_hidden} ocultado(s)"
                )),
        );
        if let Some(err) = state
            .model_probe_error
            .as_deref()
            .map(str::trim)
            .filter(|err| !err.is_empty())
        {
            result = result.child(
                div()
                    .text_size(px(10.5))
                    .text_color(theme::text_faint())
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .text_ellipsis()
                    .child(format!("Último error: {err}")),
            );
        }
        probe_block = probe_block.child(result);
    } else if visible_models == 0 {
        probe_block = probe_block.child(
            div()
                .text_size(px(11.))
                .text_color(theme::text_faint())
                .whitespace_normal()
                .child("Aún no hay modelos visibles: conecta un proveedor y descubre modelos para probarlos."),
        );
    }

    let probe_hint = if probe_running {
        "Los modelos que respondan aparecerán en el siguiente paso para que elijas tu predeterminado."
    } else if has_probe_result && probe_ok > 0 {
        "Elige tu modelo predeterminado (y su razonamiento) en el siguiente paso."
    } else {
        "Envía un ping mínimo a cada modelo visible. Los que no respondan se ocultan automáticamente; puedes reactivarlos en Ajustes → Modelos → Mostrar ocultos."
    };
    probe_block = probe_block.child(
        div()
            .text_size(px(10.5))
            .text_color(theme::text_dim())
            .whitespace_normal()
            .line_height(px(15.))
            .child(probe_hint),
    );

    let provider_block = div()
        .flex()
        .flex_col()
        .gap(px(12.))
        .w_full()
        .child(
            div()
                .text_size(px(11.))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme::text_muted())
                .child("Proveedor"),
        )
        .child(presets)
        .child(editor)
        .when(has_other_discovery, |el| el.child(other_discovery));

    // Este paso solo conecta el proveedor y ejecuta el test de salud; la
    // elección del modelo predeterminado vive en el paso siguiente.
    div()
        .flex()
        .flex_col()
        .gap(px(14.))
        .w_full()
        .child(step_heading(
            "Conecta un proveedor",
            "Añade una API key o usa una variable de entorno detectada. Al guardar, Kitsune consulta los modelos disponibles del proveedor.",
        ))
        .child(probe_block)
        .child(provider_block)
        .into_any_element()
}

// ===========================================================================
// Paso 3 — Permisos y cierre
// ===========================================================================

fn step_permissions(view: &AppView, cx: &mut Context<AppView>) -> AnyElement {
    let state = &view.state;
    let plan = state.agent_mode.is_plan();
    let accent = theme::mode_accent(plan);
    let ask_selected = state.mode == AutonomyMode::Ask;
    let auto_selected = state.mode == AutonomyMode::AutoApprove;

    let ask_card = mode_card(
        "onboarding-mode-ask",
        "Ask",
        Some("Recomendado"),
        "Pide tu aprobación antes de editar archivos o ejecutar comandos. Tú mantienes el control de cada acción.",
        IconName::ShieldCheck,
        theme::warning(),
        ask_selected,
        accent,
        cx,
        |this, _window, cx| this.set_autonomy_from_settings(AutonomyMode::Ask, cx),
    );
    let auto_card = mode_card(
        "onboarding-mode-auto",
        "Auto-Approve",
        None,
        "Avanza sin pedir confirmación: puede editar archivos o ejecutar comandos automáticamente. Úsalo solo en proyectos de confianza.",
        IconName::Zap,
        theme::danger(),
        auto_selected,
        accent,
        cx,
        |this, _window, cx| this.set_autonomy_from_settings(AutonomyMode::AutoApprove, cx),
    );

    let mut content = div()
        .flex()
        .flex_col()
        .gap(px(14.))
        .w_full()
        .child(step_heading(
            "Elige cómo trabajas",
            "Define cómo se aprueban las herramientas. El modo PLAN siempre es solo lectura y puedes cambiarlo cuando quieras.",
        ))
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(px(10.))
                .w_full()
                .child(ask_card)
                .child(auto_card),
        );

    if auto_selected {
        content = content.child(
            div()
                .flex()
                .flex_row()
                .items_start()
                .gap(px(7.))
                .w_full()
                .px(px(11.))
                .py(px(9.))
                .rounded(px(10.))
                .bg(theme::approval_bg())
                .text_size(px(11.5))
                .text_color(theme::warning())
                .whitespace_normal()
                .line_height(px(17.))
                .child(icons::icon(IconName::Warning, 13.0, theme::warning()))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child("Aviso: en Auto-Approve las herramientas pueden modificar archivos o ejecutar comandos sin pedir confirmación."),
                ),
        );
    }

    let model_active = state.current_model_is_active() && !state.model_id.trim().is_empty();
    let (model_text, model_color, model_icon) = if model_active {
        (
            format!("Modelo activo: {}", state.current_model_label()),
            theme::success(),
            IconName::Check,
        )
    } else {
        (
            "Aún sin modelo: podrás conectar un proveedor y descubrir modelos más tarde en Ajustes → Proveedores."
                .to_string(),
            theme::text_faint(),
            IconName::Info,
        )
    };

    content = content.child(
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.))
            .w_full()
            .text_size(px(11.5))
            .text_color(model_color)
            .whitespace_normal()
            .child(icons::icon(model_icon, 13.0, model_color))
            .child(div().flex_1().min_w_0().child(model_text)),
    );

    if state
        .current_model()
        .is_some_and(|model| model.supports_reasoning())
    {
        content = content.child(reasoning_effort_row(
            state,
            accent,
            "onboarding-final-reasoning",
            cx,
        ));
    }
    // Los subagentes quedan en Auto por defecto (perfil Rápido): se eligen
    // solos entre los modelos activos; se pueden cambiar en Ajustes → Roles.
    let subagent_text = if let Some(model) = state.auto_subagent_model() {
        format!(
            "Subagentes: Auto · {} → {} (configurable en Ajustes → Roles)",
            state.subagent_profile.label(),
            model.display
        )
    } else {
        format!(
            "Subagentes: Auto · {} (se elegirán al conectar modelos; configurable en Ajustes → Roles)",
            state.subagent_profile.label()
        )
    };
    content = content.child(
        div()
            .w_full()
            .text_size(px(10.5))
            .text_color(theme::text_faint())
            .whitespace_normal()
            .line_height(px(15.))
            .child(subagent_text),
    );

    // ---------- Modelo predeterminado: solo los que funcionan tras el test ----------
    let visible_models = state.visible_model_count();
    let probe_running = state.model_probe_running;
    let probe_done = state.model_probe_done;
    let probe_total = state.model_probe_total;
    let probe_ok = state.model_probe_ok;
    let working: Vec<ModelSpec> = if state.model_probe_working.is_empty() {
        Vec::new()
    } else {
        state
            .engine_models()
            .into_iter()
            .filter(|model| state.model_probe_working.iter().any(|id| id == &model.id))
            .collect()
    };

    if probe_running {
        let frac = if probe_total > 0 {
            (probe_done as f32 / probe_total as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        content = content.child(
            div()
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
                        .gap(px(8.))
                        .w_full()
                        .child(
                            div()
                                .text_size(px(11.))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme::text_muted())
                                .child("Probando salud de los modelos?"),
                        )
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(theme::warning())
                                .child(format!("{probe_done}/{probe_total}")),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .h(px(4.))
                        .rounded(px(999.))
                        .bg(rgba(0xFFFFFF12))
                        .overflow_hidden()
                        .child(
                            div()
                                .h_full()
                                .w(relative(frac))
                                .rounded(px(999.))
                                .bg(theme::fire()),
                        ),
                ),
        );
    }

    if !working.is_empty() {
        // Lista en vivo: los modelos que ya respondieron se pueden elegir
        // mientras el resto termina de probarse.
        content = content.child(working_models_section(state, &working, accent, cx));
    } else if probe_running {
        content = content.child(
            div()
                .text_size(px(11.))
                .text_color(theme::text_dim())
                .whitespace_normal()
                .line_height(px(16.))
                .child("Esperando los primeros resultados del test de salud?"),
        );
    } else if probe_done > 0 && probe_ok == 0 && visible_models > 0 {
        content = content.child(no_working_models_section(cx));
    } else if visible_models == 0 {
        content = content.child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.))
                .w_full()
                .px(px(12.))
                .py(px(10.))
                .rounded(px(10.))
                .bg(theme::code_bg())
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(theme::text_muted())
                        .whitespace_normal()
                        .line_height(px(16.))
                        .child("Aún no hay modelos visibles. Vuelve al paso anterior, conecta un proveedor y pulsa «Guardar y descubrir modelos». También puedes terminar la guía y configurarlo después en Ajustes → Proveedores."),
                ),
        );
    } else if visible_models > 0 && probe_done == 0 {
        content = content.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .w_full()
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(theme::text_faint())
                        .child(format!("{visible_models} modelo(s) sin probar.")),
                )
                .child(text_button(
                    "onboarding-final-probe",
                    "Probar modelos",
                    cx,
                    |this, _window, cx| this.probe_available_models(cx),
                )),
        );
    }

    content.into_any_element()
}

// ===========================================================================
// Componentes reutilizables
// ===========================================================================

fn model_capability_labels(model: &ModelSpec) -> Vec<&'static str> {
    let mut labels: Vec<&'static str> = Vec::new();
    if model.supports_reasoning() {
        labels.push("razonamiento");
    }
    if model.supports_vision() {
        labels.push("visión");
    }
    if model.supports_video() {
        labels.push("vídeo");
    }
    if model.supports_tools() {
        labels.push("herramientas");
    }
    labels
}

fn capability_badges(model: &ModelSpec) -> AnyElement {
    let mut badges = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(5.));
    for label in model_capability_labels(model) {
        badges = badges.child(
            div()
                .px(px(6.))
                .py(px(1.))
                .rounded(px(5.))
                .bg(rgba(0xFFFFFF0A))
                .text_size(px(9.5))
                .text_color(theme::text_faint())
                .whitespace_nowrap()
                .child(label),
        );
    }
    badges.into_any_element()
}

fn working_models_section(
    state: &crate::state::AppState,
    working: &[ModelSpec],
    accent: Rgba,
    cx: &mut Context<AppView>,
) -> AnyElement {
    let plan = state.agent_mode.is_plan();
    let mut list = div().flex().flex_col().gap(px(2.)).w_full();
    for (idx, model) in working.iter().enumerate() {
        let selected = model.id == state.model_id;
        let model_id = model.id.clone();
        let window_text = if model.context_window == 0 {
            "capacidad desconocida".to_string()
        } else {
            format!("ventana {}", format_tokens(model.context_window))
        };
        let mut title = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.))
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
                    .child(model.display.clone()),
            );
        if model.display != model.id {
            title = title.child(
                div()
                    .text_size(px(10.5))
                    .font_family("Consolas")
                    .text_color(theme::text_dim())
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .text_ellipsis()
                    .child(model.id.clone()),
            );
        }
        list = list.child(
            div()
                .id(SharedString::from(format!("onboarding-model-{idx}")))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(9.))
                .w_full()
                .px(px(8.))
                .py(px(7.))
                .rounded(px(9.))
                .bg(if selected {
                    theme::mode_selected_row(plan)
                } else {
                    rgba(0x00000000)
                })
                .cursor_pointer()
                .hover(|s| s.bg(theme::hover_row()))
                .on_click(
                    cx.listener(move |this: &mut AppView, _: &ClickEvent, _window, cx| {
                        this.set_default_model(&model_id, cx);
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
                        } else {
                            theme::border_strong()
                        })
                        .when(selected, |el| {
                            el.child(div().w(px(7.)).h(px(7.)).rounded(px(999.)).bg(accent))
                        }),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(3.))
                        .child(title)
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .flex_wrap()
                                .items_center()
                                .gap(px(4.))
                                .w_full()
                                .child(
                                    div()
                                        .text_size(px(10.5))
                                        .text_color(theme::text_faint())
                                        .whitespace_nowrap()
                                        .overflow_hidden()
                                        .text_ellipsis()
                                        .child(format!(
                                            "{} · {}",
                                            model.provider_label, window_text
                                        )),
                                )
                                .child(capability_badges(model)),
                        ),
                )
                .when(selected, |el| {
                    el.child(
                        div()
                            .flex_none()
                            .px(px(6.))
                            .py(px(2.))
                            .rounded(px(6.))
                            .bg(theme::mode_selected_row(plan))
                            .text_size(px(10.))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(accent)
                            .whitespace_nowrap()
                            .child("Predeterminado"),
                    )
                }),
        );
    }
    div()
        .flex()
        .flex_col()
        .gap(px(6.))
        .w_full()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .child(icons::icon(IconName::Check, 12.0, theme::success()))
                .child(
                    div()
                        .text_size(px(11.))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme::text_muted())
                        .whitespace_nowrap()
                        .child(format!("Modelos que funcionan ({})", working.len())),
                ),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(2.))
                .w_full()
                .px(px(4.))
                .py(px(4.))
                .rounded(px(10.))
                .bg(theme::code_bg())
                .child(list),
        )
        .into_any_element()
}

fn no_working_models_section(cx: &mut Context<AppView>) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap(px(6.))
        .w_full()
        .px(px(12.))
        .py(px(10.))
        .rounded(px(10.))
        .bg(theme::code_bg())
        .child(
            div()
                .flex()
                .flex_row()
                .items_start()
                .gap(px(7.))
                .w_full()
                .child(icons::icon(IconName::Warning, 13.0, theme::danger()))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(11.5))
                        .text_color(theme::danger())
                        .whitespace_normal()
                        .line_height(px(16.))
                        .child("Ningún modelo respondió. Revisa tu API key o conexión y vuelve a probar; no se listan modelos rotos."),
                ),
        )
        .child(
            div().flex().flex_row().w_full().child(text_button(
                "onboarding-probe-retry",
                "Probar de nuevo",
                cx,
                |this, _window, cx| this.probe_available_models(cx),
            )),
        )
        .into_any_element()
}

fn reasoning_effort_row(
    state: &crate::state::AppState,
    accent: Rgba,
    id_prefix: &'static str,
    cx: &mut Context<AppView>,
) -> AnyElement {
    let plan = state.agent_mode.is_plan();
    let current = state.current_model();
    let active = current
        .map(|model| crate::state::reasoning_effort_for_model(model, &state.reasoning_effort))
        .unwrap_or_else(|| crate::state::normalize_reasoning_effort(&state.reasoning_effort));
    let efforts: Vec<String> = match current.filter(|model| model.supports_reasoning()) {
        Some(model) => model.reasoning_options(),
        None => vec!["auto".to_string(), "off".to_string()],
    };
    let reasoning_title = if current.is_some_and(|model| model.reasoning_is_toggle()) {
        "Thinking"
    } else {
        "Razonamiento"
    };
    let mut row = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(5.))
        .w_full()
        .child(
            div()
                .text_size(px(11.))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme::text_muted())
                .whitespace_nowrap()
                .child(reasoning_title),
        );
    for effort in efforts {
        let is_active = active == effort;
        let key = effort.clone();
        row = row.child(
            div()
                .id(SharedString::from(format!("{id_prefix}-{effort}")))
                .px(px(8.))
                .py(px(3.))
                .rounded(px(7.))
                .bg(if is_active {
                    theme::mode_selected_row(plan)
                } else {
                    rgba(0xFFFFFF07)
                })
                .border_1()
                .border_color(if is_active { accent } else { theme::border() })
                .text_size(px(11.))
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
                .on_click(
                    cx.listener(move |this: &mut AppView, _: &ClickEvent, _window, cx| {
                        this.set_reasoning_effort(&key, cx);
                    }),
                )
                .child(crate::state::reasoning_effort_label(&effort)),
        );
    }
    row.into_any_element()
}

fn step_heading(title: &'static str, desc: &'static str) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap(px(6.))
        .w_full()
        .child(
            div()
                .text_size(px(21.))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme::text())
                .child(title),
        )
        .child(
            div()
                .text_size(px(12.5))
                .text_color(theme::text_muted())
                .whitespace_normal()
                .line_height(px(19.))
                .child(desc),
        )
        .into_any_element()
}

fn primary_button<F>(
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
        .justify_center()
        .gap(px(6.))
        .px(px(12.))
        .py(px(7.))
        .rounded(px(9.))
        .bg(theme::fire_soft())
        .border_1()
        .border_color(theme::fire_border())
        .text_size(px(12.))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(theme::ember_text())
        .cursor_pointer()
        .whitespace_nowrap()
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
        .py(px(6.))
        .rounded(px(8.))
        .text_size(px(12.))
        .text_color(theme::text_muted())
        .cursor_pointer()
        .whitespace_nowrap()
        .hover(|s| s.bg(theme::hover_row()).text_color(theme::text()))
        .on_click(
            cx.listener(move |this: &mut AppView, _: &ClickEvent, window, cx| {
                on_click(this, window, cx);
            }),
        )
        .child(label)
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn mode_card<F>(
    id: &'static str,
    title: &'static str,
    badge: Option<&'static str>,
    desc: &'static str,
    icon: IconName,
    icon_color: Rgba,
    selected: bool,
    accent: Rgba,
    cx: &mut Context<AppView>,
    on_click: F,
) -> AnyElement
where
    F: Fn(&mut AppView, &mut Window, &mut Context<AppView>) + 'static,
{
    let mut header = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.))
        .child(icons::icon(
            icon,
            16.0,
            if selected {
                icon_color
            } else {
                theme::text_muted()
            },
        ))
        .child(
            div()
                .text_size(px(14.))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme::text())
                .child(title),
        );
    if let Some(badge) = badge {
        header = header.child(
            div()
                .px(px(6.))
                .py(px(1.))
                .rounded(px(5.))
                .bg(theme::success_bg())
                .text_size(px(10.))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme::success())
                .whitespace_nowrap()
                .child(badge),
        );
    }

    div()
        .id(id)
        .flex_1()
        .min_w(px(230.))
        .flex()
        .flex_col()
        .gap(px(8.))
        .p(px(14.))
        .rounded(px(12.))
        .bg(if selected {
            theme::selected_row()
        } else {
            rgba(0xFFFFFF07)
        })
        .border_1()
        .border_color(if selected { accent } else { theme::border() })
        .cursor_pointer()
        .hover(|s| s.bg(theme::hover_row()))
        .on_click(
            cx.listener(move |this: &mut AppView, _: &ClickEvent, window, cx| {
                on_click(this, window, cx);
            }),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .w_full()
                .child(header)
                .child(
                    div()
                        .w(px(16.))
                        .h(px(16.))
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(999.))
                        .border_1()
                        .border_color(if selected {
                            accent
                        } else {
                            theme::border_strong()
                        })
                        .when(selected, |el| {
                            el.child(div().w(px(8.)).h(px(8.)).rounded(px(999.)).bg(accent))
                        }),
                ),
        )
        .child(
            div()
                .text_size(px(11.5))
                .text_color(theme::text_faint())
                .whitespace_normal()
                .line_height(px(17.))
                .child(desc),
        )
        .into_any_element()
}
