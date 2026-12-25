//! Iconografía SVG embebida de Kitsune V2 (estilo trazo 24×24, monocromo y
//! tintado con `text_color` mediante el renderer SVG nativo de GPUI).
//!
//! Cada icono se sirve como bytes SVG en memoria (`svg().data(...)`), sin
//! assets externos ni dependencias de red.

use gpui::{AnyElement, IntoElement, Rgba, Styled, px, svg};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IconName {
    Stop,
    Plus,
    Refresh,
    Sidebar,
    Inspector,
    Folder,
    Sparkles,
    ShieldCheck,
    ChevronDown,
    ChevronRight,
    ChevronLeft,
    Close,
    Copy,
    Terminal,
    File,
    Diff,
    Search,
    Bot,
    Flame,
    Check,
    Warning,
    Zap,
    ListPlan,
    Rewind,
    Settings,
    Key,
    Globe,
    Sliders,
    Palette,
    Info,
    Layers,
    Menu,
    ArrowUp,
    ArrowLeft,
    ArrowRight,
    GitBranch,
    Command,
    Logout,
    Edit,
    Trash,
    Image,
    Video,
}

/// Envuelve el cuerpo de un icono con el `<svg>` estándar (viewBox 24×24).
macro_rules! icon_svg {
    ($body:literal) => {
        concat!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round">"#,
            $body,
            "</svg>"
        )
        .as_bytes()
    };
}

/// Devuelve los bytes SVG del icono. Los SVG usan `currentColor` para que GPUI
/// los tiñe con el color de texto del elemento.
pub fn svg_bytes(name: IconName) -> &'static [u8] {
    match name {
        IconName::ArrowUp => icon_svg!(r#"<path d="M12 19V5"/><path d="m6 11 6-6 6 6"/>"#),
        IconName::ArrowLeft => icon_svg!(r#"<path d="M19 12H5"/><path d="m11 6-6 6 6 6"/>"#),
        IconName::ArrowRight => icon_svg!(r#"<path d="M5 12h14"/><path d="m13 6 6 6-6 6"/>"#),
        IconName::Menu => icon_svg!(r#"<path d="M4 7h16M4 12h16M4 17h16"/>"#),
        IconName::Stop => icon_svg!(
            r#"<rect x="6" y="6" width="12" height="12" rx="2" fill="currentColor" stroke="none"/>"#
        ),
        IconName::Plus => icon_svg!(r#"<path d="M12 5v14M5 12h14"/>"#),
        IconName::Refresh => {
            icon_svg!(r#"<path d="M21 12a9 9 0 1 1-2.64-6.36"/><path d="M21 3v6h-6"/>"#)
        }
        IconName::Sidebar => {
            icon_svg!(r#"<rect x="3" y="4" width="18" height="16" rx="2.5"/><path d="M9 4v16"/>"#)
        }
        IconName::Inspector => {
            icon_svg!(r#"<rect x="3" y="4" width="18" height="16" rx="2.5"/><path d="M15 4v16"/>"#)
        }
        IconName::Folder => icon_svg!(
            r#"<path d="M3 7a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2Z"/>"#
        ),
        IconName::Sparkles => icon_svg!(
            r#"<path d="m12 3 1.9 4.9L19 9.8l-5.1 1.9L12 16.6l-1.9-4.9L5 9.8l5.1-1.9Z"/><path d="m19 15 .8 2 2 .8-2 .8-.8 2-.8-2-2-.8 2-.8Z"/>"#
        ),
        IconName::ShieldCheck => icon_svg!(
            r#"<path d="M12 3 4 6v6c0 4.5 3.4 7.8 8 9 4.6-1.2 8-4.5 8-9V6Z"/><path d="m9 12 2 2 4-4.2"/>"#
        ),
        IconName::ChevronDown => icon_svg!(r#"<path d="m6 9 6 6 6-6"/>"#),
        IconName::ChevronRight => icon_svg!(r#"<path d="m9 6 6 6-6 6"/>"#),
        IconName::ChevronLeft => icon_svg!(r#"<path d="m15 6-6 6 6 6"/>"#),
        IconName::Close => icon_svg!(r#"<path d="M6 6l12 12M18 6 6 18"/>"#),
        IconName::Copy => icon_svg!(
            r#"<rect x="9" y="9" width="11" height="11" rx="2"/><path d="M5 15V6a2 2 0 0 1 2-2h9"/>"#
        ),
        IconName::Terminal => icon_svg!(r#"<path d="m5 7 5 5-5 5"/><path d="M12 17h7"/>"#),
        IconName::File => icon_svg!(
            r#"<path d="M14 3H7a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h10a2 2 0 0 0 2-2V8Z"/><path d="M14 3v5h5"/>"#
        ),
        IconName::Diff => icon_svg!(
            r#"<circle cx="6" cy="6" r="2.5"/><circle cx="18" cy="18" r="2.5"/><path d="M6 8.5v5A3.5 3.5 0 0 0 9.5 17H16"/><path d="M18 15.5v-5A3.5 3.5 0 0 0 14.5 7H8"/>"#
        ),
        IconName::Search => {
            icon_svg!(r#"<circle cx="11" cy="11" r="6.5"/><path d="m20 20-4.2-4.2"/>"#)
        }
        IconName::Bot => icon_svg!(
            r#"<rect x="4" y="8" width="16" height="12" rx="3"/><path d="M12 4v4"/><circle cx="9" cy="14" r="1.1" fill="currentColor" stroke="none"/><circle cx="15" cy="14" r="1.1" fill="currentColor" stroke="none"/><path d="M2 13h2M20 13h2"/>"#
        ),
        IconName::Flame => icon_svg!(
            r#"<path d="M12 22a7 7 0 0 0 7-7c0-3-2-5.5-4-7 .2 1.8-.8 3-2 3.5C13 8 11.5 5 9 3c.5 3-1 5-2.5 7S4 13.5 4 15a7 7 0 0 0 8 7Z"/>"#
        ),
        IconName::Check => icon_svg!(r#"<path d="m5 12.5 4.5 4.5L19 6.5"/>"#),
        IconName::Warning => icon_svg!(
            r#"<path d="M12 4 2.5 20h19Z"/><path d="M12 10v4"/><circle cx="12" cy="17" r="0.9" fill="currentColor" stroke="none"/>"#
        ),
        IconName::Zap => icon_svg!(r#"<path d="M13 2 4 14h7l-1 8 9-12h-7Z"/>"#),
        IconName::ListPlan => icon_svg!(
            r#"<path d="M9 6h12M9 12h12M9 18h12"/><circle cx="4.5" cy="6" r="1.2" fill="currentColor" stroke="none"/><circle cx="4.5" cy="12" r="1.2" fill="currentColor" stroke="none"/><circle cx="4.5" cy="18" r="1.2" fill="currentColor" stroke="none"/>"#
        ),
        IconName::Rewind => {
            icon_svg!(r#"<path d="M3 12a9 9 0 1 0 2.64-6.36"/><path d="M3 3v6h6"/>"#)
        }
        IconName::Settings => icon_svg!(
            r#"<circle cx="12" cy="12" r="3.2"/><path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 1 1-4 0v-.09a1.65 1.65 0 0 0-1-1.51 1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 1 1 0-4h.09a1.65 1.65 0 0 0 1.51-1 1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33h.01a1.65 1.65 0 0 0 1-1.51V3a2 2 0 1 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82v.01a1.65 1.65 0 0 0 1.51 1H21a2 2 0 1 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1Z"/>"#
        ),
        IconName::Key => icon_svg!(
            r#"<circle cx="7.5" cy="15.5" r="4.5"/><path d="m10.7 12.3 8.3-8.3M16 7l3 3M13.5 9.5l2 2"/>"#
        ),
        IconName::Globe => icon_svg!(
            r#"<circle cx="12" cy="12" r="9"/><path d="M3 12h18M12 3c2.5 2.5 3.8 5.6 3.8 9s-1.3 6.5-3.8 9c-2.5-2.5-3.8-5.6-3.8-9S9.5 5.5 12 3Z"/>"#
        ),
        IconName::Sliders => icon_svg!(
            r#"<path d="M4 6h10M18 6h2M4 12h4M12 12h8M4 18h12M20 18h0"/><circle cx="16" cy="6" r="2"/><circle cx="10" cy="12" r="2"/><circle cx="18" cy="18" r="2"/>"#
        ),
        IconName::Palette => icon_svg!(
            r#"<path d="M12 3a9 9 0 1 0 0 18h1.5a2 2 0 0 0 0-4H12a2 2 0 0 1 0-4h4.5A4.5 4.5 0 0 0 21 8.5C21 5.5 16.9 3 12 3Z"/><circle cx="7.5" cy="11.5" r="1" fill="currentColor" stroke="none"/><circle cx="10" cy="7.5" r="1" fill="currentColor" stroke="none"/><circle cx="15" cy="7.5" r="1" fill="currentColor" stroke="none"/>"#
        ),
        IconName::Info => icon_svg!(
            r#"<circle cx="12" cy="12" r="9"/><path d="M12 11v5"/><circle cx="12" cy="8" r="1" fill="currentColor" stroke="none"/>"#
        ),
        IconName::Layers => icon_svg!(
            r#"<path d="m12 3 9 5-9 5-9-5Z"/><path d="m3 13 9 5 9-5"/><path d="m3 17 9 5 9-5"/>"#
        ),
        IconName::GitBranch => icon_svg!(
            r#"<circle cx="6" cy="5" r="2.2"/><circle cx="6" cy="19" r="2.2"/><circle cx="18" cy="8" r="2.2"/><path d="M6 7.2v9.6M18 10.2c0 4-4 4.5-11.8 4.6"/>"#
        ),
        IconName::Command => icon_svg!(
            r#"<path d="M9 6v12M15 6v12M6 9h12M6 15h12"/><circle cx="6" cy="6" r="2"/><circle cx="18" cy="6" r="2"/><circle cx="6" cy="18" r="2"/><circle cx="18" cy="18" r="2"/>"#
        ),
        IconName::Logout => icon_svg!(
            r#"<path d="M10 4H6a2 2 0 0 0-2 2v12a2 2 0 0 0 2 2h4"/><path d="M15 8l4 4-4 4M19 12H9"/>"#
        ),
        IconName::Edit => icon_svg!(
            r#"<path d="M12 20h9"/><path d="M16.5 3.5a2.12 2.12 0 0 1 3 3L7 19l-4 1 1-4Z"/>"#
        ),
        IconName::Trash => icon_svg!(
            r#"<path d="M3 6h18"/><path d="M8 6V4a1 1 0 0 1 1-1h6a1 1 0 0 1 1 1v2"/><path d="M19 6l-1 14a2 2 0 0 1-2 2H8a2 2 0 0 1-2-2L5 6"/><path d="M10 11v6M14 11v6"/>"#
        ),
        IconName::Image => icon_svg!(
            r#"<rect x="3" y="4" width="18" height="16" rx="2.5"/><circle cx="8.5" cy="9.5" r="1.5"/><path d="m21 16-5-5-9 9"/>"#
        ),
        IconName::Video => icon_svg!(
            r#"<rect x="3" y="5" width="18" height="14" rx="2.5"/><path d="m10 9 5 3-5 3Z"/>"#
        ),
    }
}

/// Renderiza un icono SVG tintado del tamaño indicado (px).
pub fn icon(name: IconName, size: f32, color: Rgba) -> AnyElement {
    svg()
        .data(svg_bytes(name))
        .text_color(color)
        .flex_none()
        .w(px(size))
        .h(px(size))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn todos_los_iconos_son_svg_validos() {
        let all = [
            IconName::Stop,
            IconName::Plus,
            IconName::Refresh,
            IconName::Sidebar,
            IconName::Inspector,
            IconName::Folder,
            IconName::Sparkles,
            IconName::ShieldCheck,
            IconName::ChevronDown,
            IconName::ChevronRight,
            IconName::ChevronLeft,
            IconName::Close,
            IconName::Copy,
            IconName::Terminal,
            IconName::File,
            IconName::Diff,
            IconName::Search,
            IconName::Bot,
            IconName::Flame,
            IconName::Check,
            IconName::Warning,
            IconName::Zap,
            IconName::ListPlan,
            IconName::Rewind,
            IconName::Settings,
            IconName::Key,
            IconName::Globe,
            IconName::Sliders,
            IconName::Palette,
            IconName::Info,
            IconName::Layers,
            IconName::Menu,
            IconName::ArrowUp,
            IconName::ArrowLeft,
            IconName::ArrowRight,
            IconName::GitBranch,
            IconName::Command,
            IconName::Logout,
            IconName::Edit,
            IconName::Trash,
            IconName::Image,
            IconName::Video,
        ];
        for name in all {
            let text = std::str::from_utf8(svg_bytes(name)).expect("utf8");
            assert!(text.starts_with("<svg"), "{name:?} sin <svg");
            assert!(text.ends_with("</svg>"), "{name:?} sin cierre");
            assert!(
                text.contains("viewBox=\"0 0 24 24\""),
                "{name:?} sin viewBox"
            );
            assert!(text.contains("currentColor"), "{name:?} sin currentColor");
        }
    }
}
