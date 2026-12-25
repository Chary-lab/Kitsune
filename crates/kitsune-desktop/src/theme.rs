//! Tema "Modern Smoked Glass" de Kitsune V2 — paleta Carmesí Kitsune.
//!
//! Cristal ahumado real: el desenfoque lo aporta la ventana (`MicaBackdrop` en
//! Windows 11 con fallback `Blurred`); las superficies son capas translúcidas de
//! baja opacidad con matiz ciruela / azul marino profundo, borde especular de 1px
//! y un único acento Carmesí Kitsune (`#FF365E`) para BUILD y Lavanda-Índigo
//! (`#8B93FF`) para PLAN / análisis. La paleta acompañante son la camada blush
//! `#FFE6F1`, el blanco cálido `#FFFFFF`, el carmesí profundo `#D6214C`, el
//! borgoña `#A61340`, el azul marino `#000072`, la lavanda `#DAD9EB` y el gris
//! pizarra `#76778C`.

use gpui::{BoxShadow, Pixels, Rgba, hsla, px, rgba};

// ---------------------------------------------------------------------------
// Superficies de cristal ahumado (ciruela / azul marino profundo)
// ---------------------------------------------------------------------------

/// Lienzo base de lectura: rgba(12, 10, 20, 0.88) — ciruela profundo.
pub fn canvas() -> Rgba {
    rgba(0x0C0A14E0)
}
/// Superficie glass (composer, barra superior, inspector): rgba(27, 22, 38, 0.68).
pub fn card() -> Rgba {
    rgba(0x1B1626AD)
}
/// Superficie glass en hover / foco: rgba(42, 34, 56, 0.80).
pub fn card_hover() -> Rgba {
    rgba(0x2A2238CC)
}
/// Barra lateral opcional: rgba(19, 15, 29, 0.74).
pub fn sidebar() -> Rgba {
    rgba(0x130F1DBD)
}
/// Panel inspector: rgba(15, 11, 22, 0.88).
pub fn inspector() -> Rgba {
    rgba(0x0F0B16E0)
}
/// Modal flotante glass (paleta, menú ≡, popovers): rgba(24, 18, 34, 0.84).
pub fn modal() -> Rgba {
    rgba(0x181222D6)
}
/// Fondo de bloque de código / salida: rgba(8, 6, 13, 0.72).
pub fn code_bg() -> Rgba {
    rgba(0x08060DB8)
}
/// Hover sutil de filas fantasma: rgba(255, 255, 255, 0.05).
pub fn hover_row() -> Rgba {
    rgba(0xFFFFFF0D)
}
/// Burbuja de usuario: rgba(255, 255, 255, 0.05).
pub fn user_bubble() -> Rgba {
    rgba(0xFFFFFF0D)
}
/// Fila seleccionada en menús / paleta: rgba(255, 54, 94, 0.14) — Carmesí Kitsune.
pub fn selected_row() -> Rgba {
    rgba(0xFF365E24)
}
/// Fondo de aprobación pendiente: rgba(255, 184, 107, 0.08) — ámbar melocotón.
pub fn approval_bg() -> Rgba {
    rgba(0xFFB86B14)
}

// ---------------------------------------------------------------------------
// Bordes y brillo especular
// ---------------------------------------------------------------------------

/// Borde sutil: rgba(255, 255, 255, 0.08).
pub fn border() -> Rgba {
    rgba(0xFFFFFF14)
}
/// Borde de modal / foco elevado: rgba(255, 255, 255, 0.11).
pub fn border_strong() -> Rgba {
    rgba(0xFFFFFF1C)
}
/// Brillo especular superior (reflejo de luz en vidrio biselado): rgba(255, 255, 255, 0.14).
pub fn specular() -> Rgba {
    rgba(0xFFFFFF24)
}
/// Borde de foco acentuado (Carmesí Kitsune al 42 %).
pub fn focus_border() -> Rgba {
    rgba(0xFF365E6B)
}
/// Borde de foco en modo PLAN (Lavanda-Índigo al 40 %).
pub fn plan_focus_border() -> Rgba {
    rgba(0x8B93FF66)
}

// ---------------------------------------------------------------------------
// Tipografía
// ---------------------------------------------------------------------------

/// Texto principal #F7F4FA (blanco cálido).
pub fn text() -> Rgba {
    rgba(0xF7F4FAFF)
}
/// Texto secundario #A8A2B8 (gris lavanda).
pub fn text_muted() -> Rgba {
    rgba(0xA8A2B8FF)
}
/// Texto apagado #5C5670 (ciruela grisáceo).
pub fn text_dim() -> Rgba {
    rgba(0x5C5670FF)
}
/// Texto terciario legible para metadatos #7E7894 (lavanda pizarra).
pub fn text_faint() -> Rgba {
    rgba(0x7E7894FF)
}

// ---------------------------------------------------------------------------
// Acentos Kitsune
// ---------------------------------------------------------------------------

/// Acento Lavanda-Índigo #8B93FF (PLAN / análisis / enlaces).
pub fn accent() -> Rgba {
    rgba(0x8B93FFFF)
}
/// Acento principal Carmesí Kitsune #FF365E (BUILD).
pub fn fire() -> Rgba {
    rgba(0xFF365EFF)
}
/// Carmesí Kitsune claro #FF6B8A (rosa carmesí).
pub fn fire_light() -> Rgba {
    rgba(0xFF6B8AFF)
}
/// Texto rosa suave para botones glass #FFC7D5.
pub fn ember_text() -> Rgba {
    rgba(0xFFC7D5FF)
}
/// Fondo de botón glass Kitsune: rgba(255, 54, 94, 0.16).
pub fn fire_soft() -> Rgba {
    rgba(0xFF365E29)
}
/// Borde de botón glass Kitsune: rgba(255, 54, 94, 0.45).
pub fn fire_border() -> Rgba {
    rgba(0xFF365E73)
}
/// Hover de botón glass Kitsune: rgba(255, 54, 94, 0.28).
pub fn fire_hover() -> Rgba {
    rgba(0xFF365E47)
}
/// Fondo de botón glass en modo PLAN: rgba(139, 147, 255, 0.14).
pub fn plan_soft() -> Rgba {
    rgba(0x8B93FF24)
}
/// Borde de botón glass en modo PLAN: rgba(139, 147, 255, 0.45).
pub fn plan_border() -> Rgba {
    rgba(0x8B93FF73)
}
/// Hover de botón glass en modo PLAN: rgba(139, 147, 255, 0.26).
pub fn plan_hover() -> Rgba {
    rgba(0x8B93FF42)
}
/// Acento suave de fila activa para Lavanda-Índigo: rgba(139, 147, 255, 0.12).
pub fn plan_selected_row() -> Rgba {
    rgba(0x8B93FF1F)
}

// ---------------------------------------------------------------------------
// Semántica
// ---------------------------------------------------------------------------

/// Éxito / líneas añadidas.
pub fn success() -> Rgba {
    rgba(0x34D399FF)
}
/// Fondo translúcido de línea añadida (diff).
pub fn success_bg() -> Rgba {
    rgba(0x34D39926)
}
/// Advertencia #FFB86B (melocotón cálido).
pub fn warning() -> Rgba {
    rgba(0xFFB86BFF)
}
/// Error / líneas eliminadas #FF5C7A (carmesí rosado).
pub fn danger() -> Rgba {
    rgba(0xFF5C7AFF)
}
/// Fondo translúcido de línea eliminada (diff).
pub fn danger_bg() -> Rgba {
    rgba(0xFF5C7A26)
}
/// Texto de línea añadida en diffs (menta claro legible sobre `success_bg`).
pub fn diff_added_text() -> Rgba {
    rgba(0xDFFFEAFF)
}
/// Texto de línea eliminada en diffs (rosa claro legible sobre `danger_bg`).
pub fn diff_removed_text() -> Rgba {
    rgba(0xFFE0E6FF)
}
/// Texto de línea de contexto en diffs (lavanda clara legible sobre oscuro).
pub fn diff_context_text() -> Rgba {
    rgba(0xC9C4D8FF)
}

/// Acento según el modo agéntico: PLAN = Lavanda-Índigo, BUILD = Carmesí Kitsune.
pub fn mode_accent(plan: bool) -> Rgba {
    if plan { accent() } else { fire() }
}

/// Borde de foco del composer según el modo agéntico.
pub fn mode_focus_border(plan: bool) -> Rgba {
    if plan {
        plan_focus_border()
    } else {
        focus_border()
    }
}

/// Fila seleccionada según el modo agéntico.
pub fn mode_selected_row(plan: bool) -> Rgba {
    if plan {
        plan_selected_row()
    } else {
        selected_row()
    }
}

// ---------------------------------------------------------------------------
// Métricas
// ---------------------------------------------------------------------------

pub const RADIUS_CARD: Pixels = px(14.0);
pub const RADIUS_SM: Pixels = px(10.0);
pub const SIDEBAR_WIDTH: Pixels = px(240.0);
pub const INSPECTOR_WIDTH: Pixels = px(520.0);
pub const CENTER_MAX_WIDTH: Pixels = px(800.0);
/// Columna útil de mensajes/HUD (800 − 2×24 px de padding lateral). Es también
/// el ancho de la tarjeta del composer para compartir el mismo eje central.
pub const CHAT_COLUMN_WIDTH: Pixels = px(752.0);
pub const COMPOSER_MAX_WIDTH: Pixels = CHAT_COLUMN_WIDTH;
pub const SETTINGS_MAX_WIDTH: Pixels = px(960.0);
pub const SETTINGS_NAV_WIDTH: Pixels = px(210.0);
pub const TOOL_CARD_HEIGHT: Pixels = px(30.0);
pub const TOPBAR_HEIGHT: Pixels = px(38.0);

/// Sombra profunda para modales flotantes glass.
pub fn modal_shadow() -> Vec<BoxShadow> {
    vec![
        BoxShadow::new(px(0.), px(24.), hsla(0.0, 0.0, 0.0, 0.55)).blur_radius(px(64.)),
        BoxShadow::new(px(0.), px(8.), hsla(0.0, 0.0, 0.0, 0.35)).blur_radius(px(20.)),
        BoxShadow::new(px(0.), px(1.), hsla(0.0, 0.0, 1.0, 0.06)).blur_radius(px(1.)),
    ]
}

/// Sombra suave para tarjetas flotantes.
pub fn card_shadow() -> Vec<BoxShadow> {
    vec![
        BoxShadow::new(px(0.), px(12.), hsla(0.0, 0.0, 0.0, 0.38)).blur_radius(px(32.)),
        BoxShadow::new(px(0.), px(1.), hsla(0.0, 0.0, 1.0, 0.04)).blur_radius(px(1.)),
    ]
}
