#!/usr/bin/env python3
"""Paso 1 del Data Flywheel: descarga aportes de Hugging Face y los deduplica.

- Filtra duplicados exactos (SHA-256 del JSON canónico, incluyendo la base curada y lo ya visto).
- Descarta trayectorias con similitud semántica > umbral (0.85 por defecto) frente a la base
  curada, lo ya entrenado y lo aceptado en esta misma tanda, usando all-MiniLM-L6-v2.
- Deja en ``data/nuevas_unicas.jsonl`` solo lo aprovechable y actualiza el estado local en
  ``data/estado/`` (que el paso 3 subirá al dataset cuando el entrenamiento termine).
"""
from __future__ import annotations

import argparse
import shutil
import sys
from pathlib import Path

from comun import (
    DATA,
    ESTADO,
    RAIZ,
    ahora_utc,
    canonico,
    cargar_json,
    escribir_jsonl,
    exigir_env,
    env,
    guardar_json,
    leer_jsonl,
    publicar_github_output,
    sha256_texto,
    texto_tarea,
    trayectoria_valida,
)


def descargar_aporte(repo: str, token: str, destino: Path) -> None:
    from huggingface_hub import snapshot_download
    from huggingface_hub.errors import HfHubHTTPError

    if destino.exists():
        shutil.rmtree(destino)
    try:
        snapshot_download(
            repo_id=repo,
            repo_type="dataset",
            local_dir=str(destino),
            token=token or None,
            allow_patterns=["inbox/**", "state/**", "curated/**"],
        )
    except HfHubHTTPError as exc:
        estado = getattr(getattr(exc, "response", None), "status_code", None)
        if estado == 404:
            print(f"[1/3] El dataset {repo} aún no existe o está vacío; se continúa sin aportes.")
            destino.mkdir(parents=True, exist_ok=True)
            return
        raise


def tareas_de_state(raw: Path) -> list[str]:
    tareas = []
    for fila in leer_jsonl(raw / "state" / "tareas_vistas.jsonl"):
        t = fila.get("task")
        if isinstance(t, str) and t:
            tareas.append(t)
    return tareas


def textos_base(base_curada: Path) -> list[str]:
    textos = []
    for obj in leer_jsonl(base_curada):
        tr = trayectoria_valida(obj)
        if tr:
            t = texto_tarea(tr["messages"])
            if t:
                textos.append(t)
    return textos


def codificar(modelo, textos: list[str]):
    import numpy as np

    if not textos:
        return np.zeros((0, 1), dtype=np.float32)
    vector = modelo.encode(
        textos,
        batch_size=64,
        normalize_embeddings=True,
        show_progress_bar=False,
        convert_to_numpy=True,
    )
    return np.asarray(vector, dtype=np.float32)


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--entrada-local", type=Path, help="Directorio con inbox/ y state/ ya descargados (sin red)")
    ap.add_argument("--sin-semantica", action="store_true", help="Omite la deduplicación semántica (pruebas)")
    args = ap.parse_args()

    repo = env("HF_DATASET_REPO", "local/kitsune-flywheel")
    token = env("HF_TOKEN", "") or ""
    umbral = float(env("UMBRAL_SEMANTICO", "0.85"))
    max_ref = int(env("MAX_REFERENCIAS", "20000"))
    base_curada = Path(env("BASE_CURADA", str(DATA / "base_curada.jsonl")))
    modelo_id = env("MODELO_EMBEDDINGS", "sentence-transformers/all-MiniLM-L6-v2")
    raw = args.entrada_local.resolve() if args.entrada_local else RAIZ / "data" / "raw"
    if not args.entrada_local:
        descargar_aporte(exigir_env("HF_DATASET_REPO"), token, raw)
    elif not raw.is_dir():
        raise SystemExit(f"No existe el directorio de entrada local: {raw}")

    # Estado previo (autoritativo en el dataset remoto; nunca el estado local de una corrida fallida).
    vistos_previos = set(cargar_json(raw / "state" / "vistos.json", {}).get("hashes", []))
    tareas_previas = tareas_de_state(raw)[-max_ref:]
    # Replay acumulativo: todo lo aceptado en semanas anteriores vive en `curated/**` y cuenta
    # como visto/referencia para deduplicar y para que el modelo no olvide lo aprendido.
    curated_textos = []
    curated_dir = raw / "curated"
    if curated_dir.is_dir():
        for ruta in sorted(curated_dir.rglob("*.jsonl")):
            for obj in leer_jsonl(ruta):
                tr = trayectoria_valida(obj)
                if tr:
                    vistos_previos.add(sha256_texto(canonico(tr)))
                    tarea = texto_tarea(tr["messages"])
                    if tarea:
                        curated_textos.append(tarea)
    if curated_textos:
        tareas_previas = (tareas_previas + curated_textos)[-max_ref:]
    base_textos = textos_base(base_curada)
    base_hashes = set()
    for obj in leer_jsonl(base_curada):
        tr = trayectoria_valida(obj)
        if tr:
            base_hashes.add(sha256_texto(canonico(tr)))

    inbox = raw / "inbox"
    archivos = sorted(inbox.rglob("*.jsonl")) if inbox.is_dir() else []
    vistos = set(vistos_previos) | base_hashes
    candidatos, procesados, invalidos, exactos = [], [], 0, 0
    for ruta in archivos:
        procesados.append(ruta.relative_to(raw).as_posix())
        for obj in leer_jsonl(ruta):
            tr = trayectoria_valida(obj)
            if not tr:
                invalidos += 1
                continue
            huella = sha256_texto(canonico(tr))
            if huella in vistos:
                exactos += 1
                continue
            vistos.add(huella)
            tarea = texto_tarea(tr["messages"])
            if tarea:
                candidatos.append({"huella": huella, "tarea": tarea, "messages": tr["messages"]})

    referencias = (base_textos + tareas_previas)[-max_ref:]
    aceptados, sem_descartados = [], 0
    if args.sin_semantica or not candidatos:
        aceptados = list(candidatos)
    else:
        try:
            from sentence_transformers import SentenceTransformer
        except ImportError as exc:  # pragma: no cover
            raise SystemExit("Falta sentence-transformers (requirements-dedup.txt)") from exc
        modelo = SentenceTransformer(modelo_id, device="cpu")
        modelo.max_seq_length = 256
        ref_emb = codificar(modelo, referencias)
        cand_emb = codificar(modelo, [c["tarea"] for c in candidatos])
        import numpy as np

        for cand, emb in zip(candidatos, cand_emb):
            if ref_emb.shape[0] > 0:
                similitud = float(np.max(ref_emb @ emb))
                if similitud > umbral:
                    sem_descartados += 1
                    continue
            aceptados.append(cand)
            ref_emb = np.vstack([ref_emb, emb[None, :]]) if ref_emb.size else emb[None, :]

    ahora = ahora_utc()
    escribir_jsonl(DATA / "nuevas_unicas.jsonl", [{"messages": c["messages"]} for c in aceptados])
    tareas_nuevas = [{"task": c["tarea"]} for c in aceptados]
    escribir_jsonl(ESTADO / "tareas_vistas.jsonl", (tareas_previas + [c["tarea"] for c in aceptados])[-max_ref:])
    guardar_json(ESTADO / "vistos.json", {"actualizado": ahora, "hashes": sorted(vistos)})
    guardar_json(ESTADO / "procesados.json", {"fecha": ahora, "archivos": procesados})
    reporte = {
        "fecha": ahora,
        "dataset": repo,
        "archivos_inbox": len(archivos),
        "candidatos_validos_nuevos": len(candidatos),
        "descartados_exactos": exactos,
        "descartados_semanticos": sem_descartados,
        "descartados_invalidos": invalidos,
        "aceptados": len(aceptados),
        "referencias_semanticas": len(referencias) if not args.sin_semantica else 0,
        "referencias_curated": len(curated_textos),
        "umbral_semantico": umbral,
        "modelo_embeddings": None if args.sin_semantica else modelo_id,
    }
    guardar_json(DATA / "reporte_dedup.json", reporte)
    publicar_github_output(hay_nuevas="1" if aceptados else "0", n_nuevas=len(aceptados))
    print(
        "[1/3] Deduplicación: "
        f"{len(aceptados)} aceptadas de {len(candidatos)} candidatas "
        f"(exactas={exactos}, semánticas={sem_descartados}, inválidas={invalidos}, "
        f"archivos_inbox={len(archivos)}, tareas_nuevas={len(tareas_nuevas)})"
    )


if __name__ == "__main__":
    try:
        main()
    except KeyboardInterrupt:
        sys.exit(130)
