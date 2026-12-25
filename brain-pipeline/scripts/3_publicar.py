#!/usr/bin/env python3
"""Paso 3 del Data Flywheel: publica el GGUF entrenado en Hugging Face y cierra el estado.

Orden seguro: primero sube el modelo (si hubo entrenamiento), luego actualiza el estado del
dataset y elimina del inbox los ficheros ya procesados. Si la subida falla, el inbox permanece
y se reintentará en la próxima ejecución semanal. Con ``ENTRENADO=0`` solo actualiza el estado
(caso de semanas sin datos nuevos, para que el inbox no se reprocese indefinidamente).
"""
from __future__ import annotations

import argparse
import hashlib
import sys
from pathlib import Path

from comun import (
    DATA,
    ESTADO,
    RAIZ,
    ahora_utc,
    cargar_json,
    env,
    exigir_env,
    guardar_json,
    publicar_github_output,
)


def _sha256(ruta: Path) -> str:
    digest = hashlib.sha256()
    with ruta.open("rb") as fh:
        for bloque in iter(lambda: fh.read(8 * 1024 * 1024), b""):
            digest.update(bloque)
    return digest.hexdigest()


def tarjeta_modelo(meta: dict, archivo: str) -> str:
    return f"""---
base_model: {meta.get("base_model", "unsloth/Qwen3.5-0.8B")}
library_name: llama.cpp
tags:
  - kitsune
  - gguf
  - flywheel
  - qwen3.5
---

# Kitsune 1.0 0.8B — GGUF · Kitsune Power

**Kitsune 1.0 0.8B** es el modelo local gratuito de Kitsune, servido por el host embebido
**Kitsune Power** (`mistralrs`). Lo genera el ciclo semanal del Data Flywheel. Se entrena siempre desde la base limpia `{meta.get("base_model", "unsloth/Qwen3.5-0.8B")}`
con trayectorias verificadas y sanitizadas de la comunidad (70% nuevas únicas + 30% base curada).

- Archivo: `{archivo}`
- Cuantización: `{meta.get("metodo_cuantizacion", "UD-Q4_K_XL")}`
- Fecha UTC: `{meta.get("fecha_utc", ahora_utc())}`
- Trayectorias: {meta.get("n_total", "?")} ({meta.get("n_nuevas", "?")} nuevas + {meta.get("n_base", "?")} base)
- SHA-256: `{meta.get("sha256", "?")}`

Los clientes Kitsune apuntan al repo con `KITSUNE_MODEL_REPO` y descargan automáticamente
la última revisión al cambiar el hash de `main`.
"""


def subir_modelo(api, repo_modelo: str, out_dir: Path) -> dict:
    gguf_dir = out_dir / "gguf"
    ggufs = sorted(gguf_dir.glob("*.gguf"))
    if not ggufs:
        raise SystemExit(f"No hay archivos .gguf en {gguf_dir}; no se puede publicar el modelo.")
    nombre = env("NOMBRE_GGUF", "Kitsune-1.0-0.8B-UD-Q4_K_XL.gguf")
    candidato = gguf_dir / nombre
    principal = candidato if candidato.is_file() else max(ggufs, key=lambda p: p.stat().st_size)
    meta = cargar_json(gguf_dir / "flywheel_meta.json", {}) or {}
    fecha = ahora_utc()

    api.create_repo(repo_id=repo_modelo, repo_type="model", private=False, exist_ok=True)
    for archivo in ggufs:
        print(f"[3/3] Subiendo {archivo.name} ({archivo.stat().st_size / 1e6:.1f} MB) a {repo_modelo}…", flush=True)
        api.upload_file(
            path_or_fileobj=str(archivo),
            path_in_repo=archivo.name,
            repo_id=repo_modelo,
            repo_type="model",
            commit_message=f"flywheel: GGUF {fecha}",
        )
    api.upload_file(
        path_or_fileobj=(tarjeta_modelo(meta, principal.name)).encode("utf-8"),
        path_in_repo="README.md",
        repo_id=repo_modelo,
        repo_type="model",
        commit_message=f"flywheel: model card {fecha}",
    )
    info = api.model_info(repo_modelo)
    return {
        "model_repo": repo_modelo,
        "revision": getattr(info, "sha", None),
        "archivo": principal.name,
        "sha256": _sha256(principal),
        "tamano_bytes": principal.stat().st_size,
        "publicado_utc": fecha,
    }


def actualizar_dataset(api, repo_dataset: str, procesados: list[str]) -> list[str]:
    from huggingface_hub import CommitOperationAdd, CommitOperationDelete

    existentes = set(api.list_repo_files(repo_dataset, repo_type="dataset"))
    operaciones = [CommitOperationDelete(path_in_repo=rel) for rel in procesados if rel in existentes]
    for nombre in ("vistos.json", "tareas_vistas.jsonl", "ultima_publicacion.json"):
        ruta = ESTADO / nombre
        if ruta.is_file():
            operaciones.append(CommitOperationAdd(path_in_repo=f"state/{nombre}", path_or_fileobj=str(ruta)))
    if operaciones:
        api.create_commit(
            repo_id=repo_dataset,
            repo_type="dataset",
            operations=operaciones,
            commit_message=f"flywheel: estado + limpieza de inbox ({len(procesados)} ficheros)",
        )
    return [op.path_in_repo for op in operaciones if isinstance(op, CommitOperationDelete)]


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--entrenado", action="store_true", help="Indica que el paso 2 generó un GGUF nuevo")
    ap.add_argument("--sin-publicar-modelo", action="store_true", help="Solo actualiza estado y limpia inbox")
    args = ap.parse_args()

    token = exigir_env("HF_TOKEN")
    repo_dataset = exigir_env("HF_DATASET_REPO")
    repo_modelo = env("HF_MODEL_REPO", "")
    out_dir = Path(env("OUT_DIR", str(RAIZ / "out")))
    entrenado = args.entrenado or env("ENTRENADO", "0") == "1"
    procesados = (cargar_json(ESTADO / "procesados.json", {}) or {}).get("archivos", [])

    from huggingface_hub import HfApi

    api = HfApi(token=token)
    subida = None
    if entrenado and not args.sin_publicar_modelo:
        if not repo_modelo:
            raise SystemExit("Falta HF_MODEL_REPO (repo destino del GGUF) para publicar el modelo.")
        subida = subir_modelo(api, repo_modelo, out_dir)

    publicacion = {
        "fecha_utc": ahora_utc(),
        "dataset": repo_dataset,
        "entrenado": bool(entrenado and subida),
        "modelo": subida,
        "procesados": len(procesados),
    }
    guardar_json(ESTADO / "ultima_publicacion.json", publicacion)
    eliminados = actualizar_dataset(api, repo_dataset, procesados)
    publicacion["archivos_inbox_eliminados"] = len(eliminados)
    guardar_json(ESTADO / "ultima_publicacion.json", publicacion)
    guardar_json(DATA / "reporte_publicacion.json", publicacion)
    publicar_github_output(publicado="1" if subida else "0")
    if subida:
        print(f"[3/3] Modelo publicado en {subida['model_repo']} ({subida['archivo']}, sha256={subida['sha256'][:12]}…); inbox limpiado: {len(eliminados)} ficheros.")
    else:
        print(f"[3/3] Sin modelo nuevo que publicar; estado actualizado y {len(eliminados)} ficheros de inbox eliminados.")


if __name__ == "__main__":
    try:
        main()
    except KeyboardInterrupt:
        sys.exit(130)
