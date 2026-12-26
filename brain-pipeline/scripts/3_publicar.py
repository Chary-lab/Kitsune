#!/usr/bin/env python3
"""Paso 3 del Data Flywheel: publica el GGUF entrenado en Hugging Face y cierra el estado.

Orden seguro: primero sube el modelo (si hubo entrenamiento), luego actualiza el estado del
dataset y elimina del inbox los ficheros ya procesados. Si la subida falla, el inbox permanece
y se reintentará en la próxima ejecución semanal. Con ``ENTRENADO=0`` solo actualiza el estado
(caso de semanas sin datos nuevos, para que el inbox no se reprocese indefinidamente).

Versionado SemVer del modelo (base ``1.0.0``):
  - ``major``: solo cambio incompatible (p. ej. cambio de formato/contrato de herramientas),
    explícito con ``MODEL_VERSION_BUMP=major`` o ``MODEL_VERSION=x.y.z``.
  - ``minor``: mejora sustancial medible en la evaluación (``score_global`` +5 pts o más).
  - ``patch``: mejora/ajuste compatible (resto de entrenamientos).
La versión anterior se lee de ``state/version.json`` del dataset (copiado a ``data/estado``)
y la nueva se guarda en ``flywheel_meta.json``, ``version.json`` del repo de modelo, la model
card y ``state/version.json`` del dataset.

Puerta de calidad (``EVAL_MIN_DELTA``, por defecto ``0.0``; ``EVAL_MIN_GENERAL_SIN_TOOLS``,
por defecto ``0.85``): si el entrenamiento no mejora ``score_global`` o el modelo empieza a
llamar herramientas en conversación general, el GGUF **no se publica** y se conserva la
versión anterior. Para publicar sin evaluación explícitamente: ``EVAL_PERMITIR_SIN_EVAL=1``.
"""
from __future__ import annotations

import argparse
import hashlib
import re
import sys
from pathlib import Path

from comun import (
    ARCHIVO_GGUF,
    DATA,
    ESTADO,
    RAIZ,
    ahora_utc,
    cargar_json,
    env,
    exigir_env,
    guardar_json,
    normalizar_archivo_modelo,
    normalizar_repo_modelo,
    publicar_github_output,
)

VERSION_BASE = "1.0.0"
VERSION_RE = re.compile(r"^(\d+)\.(\d+)\.(\d+)$")


def _sha256(ruta: Path) -> str:
    digest = hashlib.sha256()
    with ruta.open("rb") as fh:
        for bloque in iter(lambda: fh.read(8 * 1024 * 1024), b""):
            digest.update(bloque)
    return digest.hexdigest()


def parse_version(valor: str | None) -> tuple[int, int, int] | None:
    m = VERSION_RE.match(str(valor or "").strip())
    if not m:
        return None
    return int(m.group(1)), int(m.group(2)), int(m.group(3))


def version_actual() -> str:
    estado = cargar_json(ESTADO / "version.json", {}) or {}
    version = estado.get("version") if isinstance(estado, dict) else None
    return version if parse_version(version) else VERSION_BASE


def calcular_version(actual: str, delta_score: float | None) -> tuple[str, str]:
    """Devuelve (nueva_version, motivo) aplicando SemVer según la mejora medida."""
    base = parse_version(actual) or parse_version(VERSION_BASE) or (1, 0, 0)
    forzada = (env("MODEL_VERSION", "") or "").strip()
    if forzada:
        if not parse_version(forzada):
            raise SystemExit(f"MODEL_VERSION inválida ({forzada!r}); usa SemVer X.Y.Z")
        return forzada, "versión forzada por MODEL_VERSION"
    bump = (env("MODEL_VERSION_BUMP", "") or "").strip().lower()
    if bump == "major":
        return f"{base[0] + 1}.0.0", "cambio incompatible (major)"
    if bump == "minor":
        return f"{base[0]}.{base[1] + 1}.0", "nueva capacidad (minor)"
    if bump == "patch":
        return f"{base[0]}.{base[1]}.{base[2] + 1}", "mejora compatible (patch)"
    if delta_score is None:
        return f"{base[0]}.{base[1]}.{base[2] + 1}", "reentrenamiento sin benchmark (patch)"
    if delta_score >= 0.05:
        return (
            f"{base[0]}.{base[1] + 1}.0",
            f"mejora sustancial: {delta_score * 100:+.1f} pts en score_global (minor)",
        )
    if delta_score >= 0.0:
        return (
            f"{base[0]}.{base[1]}.{base[2] + 1}",
            f"mejora compatible: {delta_score * 100:+.1f} pts en score_global (patch)",
        )
    return (
        f"{base[0]}.{base[1]}.{base[2] + 1}",
        f"reentrenamiento con regresión de {delta_score * 100:+.1f} pts en score_global (patch)",
    )


def leer_delta_eval(out_dir: Path) -> float | None:
    reporte = cargar_json(out_dir / "eval_reporte.json", {}) or {}
    if not isinstance(reporte, dict):
        return None
    delta = reporte.get("delta")
    if isinstance(delta, dict) and isinstance(delta.get("score_global"), (int, float)):
        return float(delta["score_global"])
    antes, despues = reporte.get("antes"), reporte.get("despues")
    if isinstance(antes, dict) and isinstance(despues, dict):
        try:
            return float(despues.get("score_global", 0)) - float(antes.get("score_global", 0))
        except (TypeError, ValueError):
            return None
    return None


def evaluacion_aprobada(out_dir: Path) -> tuple[bool, str]:
    """Puerta de calidad antes de publicar un GGUF entrenado."""
    reporte = cargar_json(out_dir / "eval_reporte.json", {}) or {}
    delta = leer_delta_eval(out_dir)
    if delta is None:
        if env("EVAL_PERMITIR_SIN_EVAL", "0").strip().lower() in {"1", "true", "yes", "si", "sí"}:
            return True, "sin evaluación (permitido por EVAL_PERMITIR_SIN_EVAL=1)"
        return False, "falta eval_reporte.json con score_global; no se publica sin medir"
    min_delta = float(env("EVAL_MIN_DELTA", "0.0"))
    if delta < min_delta:
        return False, f"score_global regresó {delta * 100:+.1f} pts (mínimo {min_delta * 100:+.1f})"
    despues = reporte.get("despues") or {}
    antes = reporte.get("antes") or {}
    sin_tools = despues.get("general_sin_tools_rate")
    antes_sin = antes.get("general_sin_tools_rate")
    min_sin = float(env("EVAL_MIN_GENERAL_SIN_TOOLS", "0.85"))
    if isinstance(sin_tools, (int, float)) and isinstance(antes_sin, (int, float)):
        if antes_sin > 0.0 and float(sin_tools) < min_sin:
            return (
                False,
                f"general_sin_tools_rate={float(sin_tools):.2f} < {min_sin:.2f} "
                "(el modelo llama herramientas en conversación general)",
            )
    return True, f"evaluación aprobada (score_global {delta * 100:+.1f} pts)"


def tarjeta_modelo(meta: dict, archivo: str) -> str:
    version = meta.get("version", VERSION_BASE)
    anterior = meta.get("version_anterior", VERSION_BASE)
    motivo = meta.get("version_motivo", "versión inicial")
    delta = meta.get("eval_delta_score")
    delta_linea = f"\n- Mejora eval (`score_global`): `{float(delta) * 100:+.1f}` pts" if isinstance(delta, (int, float)) else ""
    return f"""---
base_model: {meta.get("base_model", "unsloth/Qwen3.5-0.8B")}
library_name: llama.cpp
tags:
  - kitsune
  - gguf
  - flywheel
  - qwen3.5
---

# Kitsune {version}-0.8B — GGUF · Kitsune Power

**Kitsune {version}-0.8B** es el modelo local gratuito de Kitsune, servido por el host embebido
**Kitsune Power** (`llama.cpp` vía `llama-cpp-2`, sin ejecutables externos). Lo genera el ciclo
semanal del Data Flywheel desde la base limpia `{meta.get("base_model", "unsloth/Qwen3.5-0.8B")}`
con trayectorias verificadas y sanitizadas de la comunidad (70% nuevas + 30% base curada).

- Archivo: `{archivo}` (nombre estable sin versión; el SemVer vive en `version.json` y `flywheel_meta.json`)
- Versión SemVer: `{version}` (base inicial `1.0.0`; anterior `{anterior}`; {motivo}){delta_linea}
- Cuantización: `{meta.get("metodo_cuantizacion", "q4_k_m")}`
- Fecha UTC: `{meta.get("fecha_utc", ahora_utc())}`
- Trayectorias: {meta.get("n_total", "?")} ({meta.get("n_nuevas", "?")} nuevas + {meta.get("n_base", "?")} base)
- SHA-256: `{meta.get("sha256", "?")}`

Los clientes Kitsune usan por defecto este repo comunitario y descargan automáticamente la última
revisión de `main` cuando cambia, sin reiniciar la app: se avisa de la nueva versión, se descarga
en segundo plano y se instala en el siguiente turno. El detalle de versión está en
`flywheel_meta.json` y `version.json`.
"""


def subir_modelo(api, repo_modelo: str, out_dir: Path, version: str, info_version: dict) -> dict:
    gguf_dir = out_dir / "gguf"
    ggufs = sorted(gguf_dir.glob("*.gguf"))
    if not ggufs:
        raise SystemExit(f"No hay archivos .gguf en {gguf_dir}; no se puede publicar el modelo.")
    nombre = normalizar_archivo_modelo(env("NOMBRE_GGUF", ARCHIVO_GGUF)) or ARCHIVO_GGUF
    candidato = gguf_dir / nombre
    principal = candidato if candidato.is_file() else max(ggufs, key=lambda p: p.stat().st_size)
    meta_path = gguf_dir / "flywheel_meta.json"
    meta = cargar_json(meta_path, {}) or {}
    fecha = ahora_utc()
    meta.update(
        {
            "version": version,
            "version_anterior": info_version.get("anterior", VERSION_BASE),
            "version_motivo": info_version.get("motivo", ""),
            "version_fecha_utc": fecha,
        }
    )
    if info_version.get("delta_score") is not None:
        meta["eval_delta_score"] = info_version["delta_score"]
    guardar_json(meta_path, meta)

    api.create_repo(repo_id=repo_modelo, repo_type="model", private=False, exist_ok=True)
    for archivo in ggufs:
        print(f"[3/3] Subiendo {archivo.name} ({archivo.stat().st_size / 1e6:.1f} MB) a {repo_modelo}…", flush=True)
        api.upload_file(
            path_or_fileobj=str(archivo),
            path_in_repo=archivo.name,
            repo_id=repo_modelo,
            repo_type="model",
            commit_message=f"flywheel: GGUF v{version} {fecha}",
        )
    api.upload_file(
        path_or_fileobj=str(meta_path),
        path_in_repo="flywheel_meta.json",
        repo_id=repo_modelo,
        repo_type="model",
        commit_message=f"flywheel: meta v{version} {fecha}",
    )
    version_json = {
        "version": version,
        "anterior": info_version.get("anterior", VERSION_BASE),
        "motivo": info_version.get("motivo", ""),
        "delta_score": info_version.get("delta_score"),
        "fecha_utc": fecha,
    }
    api.upload_file(
        path_or_fileobj=(json_compacto(version_json) + "\n").encode("utf-8"),
        path_in_repo="version.json",
        repo_id=repo_modelo,
        repo_type="model",
        commit_message=f"flywheel: versión {version}",
    )
    api.upload_file(
        path_or_fileobj=(tarjeta_modelo(meta, principal.name)).encode("utf-8"),
        path_in_repo="README.md",
        repo_id=repo_modelo,
        repo_type="model",
        commit_message=f"flywheel: model card v{version} {fecha}",
    )
    info = api.model_info(repo_modelo)
    return {
        "model_repo": repo_modelo,
        "version": version,
        "revision": getattr(info, "sha", None),
        "archivo": principal.name,
        "sha256": _sha256(principal),
        "tamano_bytes": principal.stat().st_size,
        "publicado_utc": fecha,
    }


def json_compacto(obj) -> str:
    import json

    return json.dumps(obj, ensure_ascii=False, indent=2)


def actualizar_dataset(api, repo_dataset: str, procesados: list[str]) -> list[str]:
    from huggingface_hub import CommitOperationAdd, CommitOperationDelete

    existentes = set(api.list_repo_files(repo_dataset, repo_type="dataset"))
    operaciones = [CommitOperationDelete(path_in_repo=rel) for rel in procesados if rel in existentes]
    for nombre in ("vistos.json", "tareas_vistas.jsonl", "ultima_publicacion.json", "version.json"):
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
    repo_modelo = normalizar_repo_modelo(env("HF_MODEL_REPO", ""))
    out_dir = Path(env("OUT_DIR", str(RAIZ / "out")))
    entrenado = args.entrenado or env("ENTRENADO", "0") == "1"
    procesados = (cargar_json(ESTADO / "procesados.json", {}) or {}).get("archivos", [])

    from huggingface_hub import HfApi

    api = HfApi(token=token)
    version_previa = version_actual()
    delta = leer_delta_eval(out_dir)
    version_nueva = version_previa
    info_version = {
        "anterior": version_previa,
        "motivo": "sin entrenamiento nuevo",
        "delta_score": delta,
    }
    subida = None
    rechazo = None
    if entrenado and not args.sin_publicar_modelo:
        if not repo_modelo:
            raise SystemExit("Falta HF_MODEL_REPO (repo destino del GGUF) para publicar el modelo.")
        aprobada, motivo_eval = evaluacion_aprobada(out_dir)
        if aprobada:
            version_nueva, motivo = calcular_version(version_previa, delta)
            info_version.update({"anterior": version_previa, "motivo": motivo, "delta_score": delta})
            subida = subir_modelo(api, repo_modelo, out_dir, version_nueva, info_version)
            guardar_json(
                ESTADO / "version.json",
                {
                    "version": version_nueva,
                    "anterior": version_previa,
                    "motivo": motivo,
                    "delta_score": delta,
                    "fecha_utc": ahora_utc(),
                },
            )
            print(f"[3/3] Versión SemVer: {version_previa} → {version_nueva} ({motivo})", flush=True)
        else:
            rechazo = motivo_eval
            version_nueva = version_previa
            info_version.update(
                {
                    "anterior": version_previa,
                    "motivo": f"rechazado por evaluación: {motivo_eval}",
                    "delta_score": delta,
                }
            )
            print(f"[3/3] Modelo NO publicado: {motivo_eval}. Se conserva v{version_previa}.", flush=True)

    publicacion = {
        "fecha_utc": ahora_utc(),
        "dataset": repo_dataset,
        "version": version_nueva,
        "version_anterior": version_previa,
        "version_motivo": info_version.get("motivo"),
        "eval_delta_score": delta,
        "entrenado": bool(entrenado and subida),
        "modelo": subida,
        "rechazado": bool(rechazo),
        "rechazo_motivo": rechazo,
        "procesados": len(procesados),
    }
    guardar_json(ESTADO / "ultima_publicacion.json", publicacion)
    eliminados = actualizar_dataset(api, repo_dataset, procesados)
    publicacion["archivos_inbox_eliminados"] = len(eliminados)
    guardar_json(ESTADO / "ultima_publicacion.json", publicacion)
    guardar_json(DATA / "reporte_publicacion.json", publicacion)
    publicar_github_output(publicado="1" if subida else "0", version=version_nueva)
    if subida:
        print(f"[3/3] Modelo v{version_nueva} publicado en {subida['model_repo']} ({subida['archivo']}, sha256={subida['sha256'][:12]}…); inbox limpiado: {len(eliminados)} ficheros.")
    else:
        print(f"[3/3] Sin modelo nuevo que publicar (versión actual {version_nueva}); estado actualizado y {len(eliminados)} ficheros de inbox eliminados.")


if __name__ == "__main__":
    try:
        main()
    except KeyboardInterrupt:
        sys.exit(130)
