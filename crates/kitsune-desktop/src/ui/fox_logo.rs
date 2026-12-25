//! Insignia oficial de Kitsune V2: mascota kitsune sobre placa rosa suave
//! (`resources/icon.png`), embebida en el binario y decodificada una sola vez
//! por proceso.
//!
//! Se renderiza con el elemento `img` nativo de GPUI y esquinas redondeadas
//! proporcionales al tamaño, legible desde 14px.

use std::sync::{Arc, OnceLock};

use gpui::{AnyElement, Image, ImageFormat, ObjectFit, img, prelude::*, px};

/// PNG de la mascota embebido en tiempo de compilación.
const MASCOT_PNG: &[u8] = include_bytes!("../../../../resources/icon.png");

/// Imagen decodificada una única vez por proceso y compartida entre frames.
static MASCOT: OnceLock<Arc<Image>> = OnceLock::new();

fn mascot() -> Arc<Image> {
    MASCOT
        .get_or_init(|| Arc::new(Image::from_bytes(ImageFormat::Png, MASCOT_PNG.to_vec())))
        .clone()
}

/// Devuelve la insignia de la mascota Kitsune como icono GPUI del tamaño
/// indicado (px).
pub fn render(size: f32) -> AnyElement {
    let side = px(size);
    img(mascot())
        .w(side)
        .h(side)
        .flex_none()
        .rounded(px((size * 0.215).max(2.0)))
        .object_fit(ObjectFit::Cover)
        .into_any_element()
}
