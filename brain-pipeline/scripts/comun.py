"""Utilidades compartidas por los scripts del Data Flywheel de Kitsune."""
from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
from typing import Iterable, Iterator

RAIZ = Path(__file__).resolve().parent.parent
DATA = RAIZ / "data"
ESTADO = DATA / "estado"
ROLES_VALIDOS = {"system", "user", "assistant", "tool"}
MAX_MENSAJES = 64
MAX_CONTENIDO = 120_000

# Identidad estable del artefacto (sin versión): el SemVer vive solo en version.json,
# flywheel_meta.json, la model card y la UI. Estos nombres nunca deben llevar versión.
REPO_MODELO = "Kitsune-0.8B-GGUF"
ARCHIVO_GGUF = "Kitsune-0.8B-Q4_K_M.gguf"
# Nombres legados (hasta 1.1.0) que se normalizan automáticamente para no romper entornos.
REPO_MODELO_LEGADO = "Kitsune-1.0-0.8B-GGUF"
ARCHIVO_GGUF_LEGADO = "Kitsune-1.0-0.8B-Q4_K_M.gguf"


def normalizar_repo_modelo(repo: str | None) -> str:
    """Migra el slug legado con `1.0` al repo estable sin versión."""
    valor = (repo or "").strip()
    if valor.endswith("/" + REPO_MODELO_LEGADO):
        return valor[: -len(REPO_MODELO_LEGADO)] + REPO_MODELO
    return valor


def normalizar_archivo_modelo(nombre: str | None) -> str:
    """Migra el nombre legado del GGUF al nombre estable sin versión."""
    valor = (nombre or "").strip()
    if valor == ARCHIVO_GGUF_LEGADO:
        return ARCHIVO_GGUF
    if valor.endswith("-mmproj-F16.gguf") and valor.startswith(ARCHIVO_GGUF_LEGADO[: -len(".gguf")]):
        return ARCHIVO_GGUF[: -len(".gguf")] + valor[len(ARCHIVO_GGUF_LEGADO) - len(".gguf") :]
    return valor


def env(nombre: str, defecto: str | None = None) -> str | None:
    valor = os.environ.get(nombre)
    return valor if valor not in (None, "") else defecto


def exigir_env(nombre: str) -> str:
    valor = env(nombre)
    if not valor:
        raise SystemExit(f"Falta la variable de entorno obligatoria {nombre}")
    return valor


def ahora_utc() -> str:
    from datetime import datetime, timezone

    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def canonico(obj) -> str:
    return json.dumps(obj, ensure_ascii=False, sort_keys=True, separators=(",", ":"))


def sha256_texto(texto: str) -> str:
    return hashlib.sha256(texto.encode("utf-8")).hexdigest()


def trayectoria_valida(obj) -> dict | None:
    """Devuelve la trayectoria normalizada ``{"messages": [{role, content}]}`` o ``None``."""
    if not isinstance(obj, dict):
        return None
    msgs = obj.get("messages")
    if not isinstance(msgs, list) or not 2 <= len(msgs) <= MAX_MENSAJES:
        return None
    limpios = []
    for m in msgs:
        if not isinstance(m, dict):
            return None
        rol, contenido = m.get("role"), m.get("content")
        if rol not in ROLES_VALIDOS or not isinstance(contenido, str) or len(contenido) > MAX_CONTENIDO:
            return None
        limpios.append({"role": rol, "content": contenido})
    if not any(m["role"] == "user" for m in limpios):
        return None
    if limpios[-1]["role"] != "assistant" or not limpios[-1]["content"].strip():
        return None
    return {"messages": limpios}


def leer_jsonl(ruta) -> Iterator[dict]:
    ruta = Path(ruta)
    if not ruta.is_file():
        return
    with ruta.open("r", encoding="utf-8", errors="replace") as fh:
        for linea in fh:
            linea = linea.strip()
            if not linea:
                continue
            try:
                obj = json.loads(linea)
            except json.JSONDecodeError:
                continue
            if isinstance(obj, dict):
                yield obj


def escribir_jsonl(ruta, filas: Iterable[dict]) -> int:
    ruta = Path(ruta)
    ruta.parent.mkdir(parents=True, exist_ok=True)
    total = 0
    with ruta.open("w", encoding="utf-8", newline="\n") as fh:
        for fila in filas:
            fh.write(json.dumps(fila, ensure_ascii=False) + "\n")
            total += 1
    return total


def guardar_json(ruta, obj) -> None:
    ruta = Path(ruta)
    ruta.parent.mkdir(parents=True, exist_ok=True)
    ruta.write_text(json.dumps(obj, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")


def cargar_json(ruta, defecto=None):
    ruta = Path(ruta)
    if not ruta.is_file():
        return defecto
    try:
        return json.loads(ruta.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        return defecto


def texto_tarea(messages: list[dict]) -> str:
    """Texto representativo de la tarea: primer mensaje de usuario, recortado."""
    for m in messages:
        if m["role"] == "user" and m["content"].strip():
            return m["content"].strip()[:2000]
    return ""


def publicar_github_output(**valores) -> None:
    ruta = env("GITHUB_OUTPUT")
    if not ruta:
        return
    with open(ruta, "a", encoding="utf-8") as fh:
        for clave, valor in valores.items():
            fh.write(f"{clave}={valor}\n")
