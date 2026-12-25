"""Genera resources/mascot.png, resources/icon.png y resources/icon.ico desde la
ilustración original del kitsune (JPG de alta resolución).

Uso: python scripts/generate-icon.py [ruta-al-jpg-original]
Si no se pasa ruta, usa resources/mascot.png ya optimizado como fuente.
"""
from __future__ import annotations

import io
import struct
import sys
from pathlib import Path

from PIL import Image, ImageDraw, ImageFilter

ROOT = Path(__file__).resolve().parent.parent
RES = ROOT / "resources"
MASCOT = RES / "mascot.png"
OUT_PNG = RES / "icon.png"
OUT_ICO = RES / "icon.ico"
MASTER = 1024


def content_bbox(img: Image.Image, bg: tuple[int, int, int], tol: int = 18) -> tuple[int, int, int, int]:
    """Bounding box aproximado del personaje (píxeles distintos al fondo rosa)."""
    small = img.convert("RGB").resize((512, 512), Image.BILINEAR)
    px = small.load()
    min_x, min_y, max_x, max_y = 511, 511, 0, 0
    for y in range(512):
        for x in range(512):
            r, g, b = px[x, y]
            if abs(r - bg[0]) > tol or abs(g - bg[1]) > tol or abs(b - bg[2]) > tol:
                min_x = min(min_x, x)
                min_y = min(min_y, y)
                max_x = max(max_x, x)
                max_y = max(max_y, y)
    sx = img.width / 512.0
    sy = img.height / 512.0
    return (
        int(min_x * sx),
        int(min_y * sy),
        int((max_x + 1) * sx),
        int((max_y + 1) * sy),
    )


def build_mascot(src_path: Path) -> Image.Image:
    img = Image.open(src_path).convert("RGB")
    bg = img.getpixel((2, 2))
    x0, y0, x1, y1 = content_bbox(img, bg)
    bw, bh = x1 - x0, y1 - y0
    # Margen generoso para que la insignia respire dentro del mosaico redondeado.
    side = int(max(bw, bh) * 1.16)
    cx = x0 + bw // 2
    cy = y0 + bh // 2
    left = max(0, cx - side // 2)
    top = max(0, cy - side // 2)
    right = min(img.width, left + side)
    bottom = min(img.height, top + side)
    # Si el recorte toca el borde, recolocamos para mantener el cuadrado.
    if right - left < side:
        left = max(0, right - side)
    if bottom - top < side:
        top = max(0, bottom - side)
    crop = img.crop((left, top, right, bottom))
    canvas = Image.new("RGB", (side, side), bg)
    canvas.paste(crop, (0, 0))
    # Lienzo maestro 1024 con antialiasing.
    master = canvas.resize((MASTER, MASTER), Image.LANCZOS)
    return master


def rounded_tile(img: Image.Image, radius_ratio: float = 0.215) -> Image.Image:
    """Aplica esquinas redondeadas con supersampling y un borde interior sutil."""
    ss = 4
    w, h = img.size[0] * ss, img.size[1] * ss
    big = img.resize((w, h), Image.LANCZOS).convert("RGBA")
    mask = Image.new("L", (w, h), 0)
    inset = int(w * 0.028)
    radius = int(w * radius_ratio)
    ImageDraw.Draw(mask).rounded_rectangle((inset, inset, w - 1 - inset, h - 1 - inset), radius=radius, fill=255)
    tile = Image.new("RGBA", (w, h), (0, 0, 0, 0))
    # Fondo de la placa: rosa del arte con degradado muy leve para dar profundidad.
    bg = (255, 230, 241, 255)
    backdrop = Image.new("RGBA", (w, h), bg)
    backdrop.paste(big, (0, 0))
    tile.paste(backdrop, (0, 0), mask)
    # Borde interior 1px-ish con contraste suave.
    border = Image.new("RGBA", (w, h), (0, 0, 0, 0))
    ImageDraw.Draw(border).rounded_rectangle(
        (inset, inset, w - 1 - inset, h - 1 - inset),
        radius=radius,
        outline=(120, 24, 54, 38),
        width=max(2, int(w * 0.004)),
    )
    tile.alpha_composite(border)
    # Highlight especular superior muy suave.
    sheen = Image.new("RGBA", (w, h), (0, 0, 0, 0))
    ImageDraw.Draw(sheen).ellipse((-int(w * 0.2), -int(h * 0.75), int(w * 1.2), int(h * 0.28)), fill=(255, 255, 255, 38))
    sheen_masked = Image.new("RGBA", (w, h), (0, 0, 0, 0))
    sheen_masked.paste(sheen, (0, 0), mask)
    tile.alpha_composite(sheen_masked)
    return tile.resize((img.size[0], img.size[1]), Image.LANCZOS)


def build_face_tile(master: Image.Image, size: int) -> Image.Image:
    """Para tamaños muy pequeños: recorte centrado en la cara para que se lea bien."""
    w, h = master.size
    # La cara ocupa aprox. el centro-superior del personaje (orejas + rostro).
    crop_w = int(w * 0.62)
    crop_h = int(h * 0.58)
    left = (w - crop_w) // 2
    top = int(h * 0.10)
    face = master.crop((left, top, left + crop_w, top + crop_h)).resize((size, size), Image.LANCZOS)
    return face


def main() -> None:
    if len(sys.argv) > 1:
        src = Path(sys.argv[1])
    elif MASCOT.exists():
        src = MASCOT
    else:
        raise SystemExit("Uso: python scripts/generate-icon.py <imagen.jpg>")
    master = build_mascot(src)
    # Guarda la insignia optimizada (cuadrada, sin esquinas redondeadas) para la UI.
    master.save(MASCOT, optimize=True)
    tile = rounded_tile(master)
    tile.resize((512, 512), Image.LANCZOS).save(OUT_PNG, optimize=True)

    # Tamaños grandes: personaje completo; tamaños pequeños: primer plano de la cara.
    frames: list[tuple[int, bytes]] = []
    for size in [256, 128, 64, 48]:
        buf = io.BytesIO()
        tile.resize((size, size), Image.LANCZOS).save(buf, format="PNG", optimize=True)
        frames.append((size, buf.getvalue()))
    for small in [32, 24, 16]:
        face = build_face_tile(master, small)
        buf = io.BytesIO()
        rounded_tile(face, radius_ratio=0.20).save(buf, format="PNG", optimize=True)
        frames.append((small, buf.getvalue()))
    write_ico(OUT_ICO, frames)
    print(f"OK {OUT_ICO} ({OUT_ICO.stat().st_size} bytes), {OUT_PNG} y {MASCOT}")


def write_ico(path: Path, frames: list[tuple[int, bytes]]) -> None:
    """Escribe un .ico con entradas PNG para todos los tamaños (soporte Windows Vista+)."""
    frames = sorted(frames, key=lambda item: item[0])
    header = struct.pack("<HHH", 0, 1, len(frames))
    offset = 6 + 16 * len(frames)
    entries = bytearray()
    payload = bytearray()
    for size, data in frames:
        dim = 0 if size >= 256 else size
        entries += struct.pack(
            "<BBBBHHII",
            dim,
            dim,
            0,
            0,
            1,
            32,
            len(data),
            offset,
        )
        payload += data
        offset += len(data)
    path.write_bytes(header + bytes(entries) + bytes(payload))


if __name__ == "__main__":
    main()
