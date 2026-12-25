"""Kitsune Power · Data Flywheel — runner semanal para Kaggle (GPU + Unsloth).

Ejecuta el ciclo completo dentro de una sesión de Kaggle con Internet y GPU:
  1) descarga scripts/base curada del dataset privado de Hugging Face,
  2) deduplica los aportes nuevos del inbox — o, si el dataset ya contiene el
     seed curado (`seed_10k.jsonl` + `base_curada_3k.jsonl`), lo usa directamente
     sin pasar por el dedup del inbox,
  3) entrena Kitsune 1.0.0-0.8B (70% nuevas + 30% base) y exporta GGUF,
  4) publica el GGUF en el repo de modelo y actualiza el estado del dataset.

En modo semanal exige al menos `MIN_NUEVAS` (1000 por defecto) trayectorias nuevas únicas; si no
las hay, conserva el inbox y no entrena. `FORZAR_ENTRENAMIENTO=1` permite una mejora crítica.
El modo seed (`KITSUNE_SEED_MODE=1`) es solo para la beta manual de 10k.

En modo seed evalúa la base antes y después del entrenamiento (`eval_set.jsonl`)
y sube el reporte comparativo a `reports/eval_reporte_latest.json` del dataset.

El token de Hugging Face se lee del secreto de Kaggle `HF_TOKEN`
(Add-ons → Secrets) o de la variable de entorno `HF_TOKEN`.

Sustituye `TU_USUARIO` en `HF_DATASET_REPO` / `HF_MODEL_REPO` (o define esas
variables en el notebook / kernel) por tu usuario u organización de Hugging Face.
"""
from __future__ import annotations

import json
import os
import random
import shutil
import subprocess
import sys
import time
from pathlib import Path

DATASET_REPO = os.environ.get("HF_DATASET_REPO", "").strip() or "TU_USUARIO/kitsune-flywheel"
MODEL_REPO = os.environ.get("HF_MODEL_REPO", "").strip() or "TU_USUARIO/Kitsune-1.0-0.8B-GGUF"
BASE_MODEL = os.environ.get("BASE_MODEL", "unsloth/Qwen3.5-0.8B")
NOMBRE_GGUF = "Kitsune-1.0-0.8B-Q4_K_M.gguf"
# Mínimo de trayectorias nuevas únicas para entrenar en modo semanal (Unsloth recomienda
# >1.000 filas para resultados óptimos). Si no se alcanza, el inbox queda intacto y se
# acumula para la próxima semana.
MIN_NUEVAS = int(os.environ.get("MIN_NUEVAS", "1000"))
# Override manual para mejoras críticas: permite entrenar con menos de MIN_NUEVAS.
FORZAR_ENTRENAMIENTO = os.environ.get("FORZAR_ENTRENAMIENTO", "0").strip().lower() in {"1", "true", "yes", "si", "sí"}
# El modo seed (10k beta) requiere activarlo explícitamente; nunca debe activarse solo
# en las corridas semanales aunque los archivos seed sigan en el dataset.
SEED_MODE = os.environ.get("KITSUNE_SEED_MODE", "0").strip().lower() in {"1", "true", "yes", "si", "sí"}
SCRIPTS = ["comun.py", "1_deduplicar.py", "2_entrenar.py", "3_publicar.py", "evaluar.py"]


def log(msg: str) -> None:
    print(f"[flywheel {time.strftime('%H:%M:%S')}] {msg}", flush=True)


def get_hf_token() -> str:
    token = os.environ.get("HF_TOKEN", "").strip()
    if token:
        return token
    try:
        from kaggle_secrets import UserSecretsClient

        token = UserSecretsClient().get_secret("HF_TOKEN").strip()
    except Exception as exc:  # noqa: BLE001
        raise SystemExit(
            "Falta el secreto HF_TOKEN de Kaggle (Add-ons → Secrets): " + str(exc)
        ) from exc
    if not token:
        raise SystemExit("El secreto HF_TOKEN de Kaggle está vacío.")
    return token


def run(cmd: list[str], env: dict[str, str] | None = None, check: bool = True) -> int:
    log("$ " + " ".join(cmd))
    code = subprocess.run(cmd, env=env, text=True).returncode
    if check and code != 0:
        raise SystemExit(f"Fallo ({code}): {' '.join(cmd)}")
    return code


def main() -> None:
    token = get_hf_token()
    os.environ["HF_TOKEN"] = token
    try:
        gpu = subprocess.run(
            ["nvidia-smi", "--query-gpu=name,memory.total", "--format=csv,noheader"],
            text=True,
            capture_output=True,
        ).stdout.strip()
    except Exception:  # noqa: BLE001
        gpu = "(nvidia-smi no disponible)"
    log(f"GPU: {gpu or '(ninguna detectada)'}")

    run([sys.executable, "-m", "pip", "install", "-q", "--upgrade", "pip"])
    pkgs = [
        "unsloth",
        "trl",
        "peft",
        "accelerate",
        "datasets",
        "sentence-transformers",
        "huggingface_hub>=0.26",
        "bitsandbytes",
        "sentencepiece",
        "protobuf",
        "gguf",
    ]
    run([sys.executable, "-m", "pip", "install", "-q", *pkgs])

    from huggingface_hub import HfApi, snapshot_download

    raw = Path("/kaggle/temp/kitsune-hf")
    if raw.exists():
        shutil.rmtree(raw)
    log("Descargando scripts, dataset semilla y evaluación desde el dataset privado…")
    patrones = ["base_curada.jsonl", "base_curada_3k.jsonl", "eval_set.jsonl", "state/**", "curated/**", "pipeline/**"]
    if SEED_MODE:
        patrones.append("seed_10k.jsonl")
    snapshot_download(
        repo_id=DATASET_REPO,
        repo_type="dataset",
        local_dir=str(raw),
        token=token,
        allow_patterns=patrones,
    )

    work = Path("/kaggle/temp/kitsune-brain")
    if work.exists():
        shutil.rmtree(work)
    (work / "scripts").mkdir(parents=True)
    (work / "data").mkdir(parents=True)
    for name in SCRIPTS:
        origen = raw / "pipeline" / "scripts" / name
        if origen.is_file():
            shutil.copy2(origen, work / "scripts" / name)
    # Estado remoto autoritativo (incluye version.json para el bump SemVer).
    estado_remoto = raw / "state"
    if estado_remoto.is_dir():
        shutil.copytree(estado_remoto, work / "data" / "estado", dirs_exist_ok=True)
    version_previa = "1.0.0"
    version_file = work / "data" / "estado" / "version.json"
    if version_file.is_file():
        try:
            version_previa = json.loads(version_file.read_text(encoding="utf-8")).get("version", "1.0.0")
        except Exception:  # noqa: BLE001
            version_previa = "1.0.0"
    log(f"Versión SemVer previa: {version_previa}")

    seed_10k = raw / "seed_10k.jsonl"
    base_3k = raw / "base_curada_3k.jsonl"
    eval_set = raw / "eval_set.jsonl"
    seed_mode = (
        SEED_MODE
        and seed_10k.is_file()
        and seed_10k.stat().st_size > 0
        and base_3k.is_file()
        and base_3k.stat().st_size > 0
    )
    if SEED_MODE and not seed_mode:
        log("Aviso: KITSUNE_SEED_MODE=1 pero faltan seed_10k.jsonl/base_curada_3k.jsonl; se usa modo semanal.")

    out_dir = Path("/kaggle/temp/kitsune-out")
    if out_dir.exists():
        shutil.rmtree(out_dir)
    env = os.environ.copy()
    env.update(
        {
            "HF_TOKEN": token,
            "HF_DATASET_REPO": DATASET_REPO,
            "HF_MODEL_REPO": MODEL_REPO,
            "BASE_MODEL": BASE_MODEL,
            "OUT_DIR": str(out_dir),
            "NOMBRE_GGUF": NOMBRE_GGUF,
            "MIN_NUEVAS": str(MIN_NUEVAS),
            "FORZAR_ENTRENAMIENTO": "1" if FORZAR_ENTRENAMIENTO else "0",
            "TOKENIZERS_PARALLELISM": "false",
            "PYTHONUNBUFFERED": "1",
        }
    )

    if seed_mode:
        shutil.copy2(seed_10k, work / "data" / "seed_10k.jsonl")
        shutil.copy2(base_3k, work / "data" / "base_curada.jsonl")
        if eval_set.is_file():
            shutil.copy2(eval_set, work / "data" / "eval_set.jsonl")
        env.update(
            {
                "NUEVAS_PATH": str(work / "data" / "seed_10k.jsonl"),
                "BASE_CURADA": str(work / "data" / "base_curada.jsonl"),
                "MAX_LEN": "2048",
                "BATCH_SIZE": "2",
                "GRAD_ACC": "8",
                "EPOCAS": "1",
                "WARMUP_STEPS": "30",
                "PROPORCION_BASE": "0.30",
                "EVAL_BATCH": os.environ.get("EVAL_BATCH", "8"),
                "EVAL_MAX_NEW_TOKENS": os.environ.get("EVAL_MAX_NEW_TOKENS", "256"),
            }
        )
        if eval_set.is_file():
            env["EVAL_PATH"] = str(work / "data" / "eval_set.jsonl")
        report = {
            "modo": "seed_10k",
            "aceptados": sum(1 for l in seed_10k.open(encoding="utf-8") if l.strip()),
            "base": sum(1 for l in base_3k.open(encoding="utf-8") if l.strip()),
            "nota": "seed ya curado; se omite la deduplicación del inbox",
        }
        log("Modo seed: " + json.dumps(report, ensure_ascii=False))
    else:
        # Base curada preferente: las 3k curadas si están; si no, la base histórica.
        base = base_3k if base_3k.is_file() and base_3k.stat().st_size > 0 else raw / "base_curada.jsonl"
        if not base.is_file():
            raise SystemExit("Falta base_curada_3k.jsonl o base_curada.jsonl en el dataset.")
        shutil.copy2(base, work / "data" / "base_curada.jsonl")
        env["BASE_CURADA"] = str(work / "data" / "base_curada.jsonl")
        log("Paso 1/3 · Deduplicación (SHA-256 + similitud semántica > 85%)")
        run([sys.executable, str(work / "scripts" / "1_deduplicar.py")], env=env)
        report = json.loads((work / "data" / "reporte_dedup.json").read_text(encoding="utf-8"))
        log("Dedup: " + json.dumps(report, ensure_ascii=False))

    entrenado = False
    aceptados = int(report.get("aceptados", 0) or 0)
    if not seed_mode and aceptados == 0:
        log("Sin trayectorias nuevas únicas: no se entrena esta semana.")
    elif not seed_mode and aceptados < MIN_NUEVAS and not FORZAR_ENTRENAMIENTO:
        log(
            f"Se omite el entrenamiento: {aceptados} trayectorias nuevas < mínimo {MIN_NUEVAS}. "
            "El inbox se conserva para acumular en la próxima semana."
        )
        return
    else:
        if not seed_mode and aceptados < MIN_NUEVAS:
            log(f"Entrenamiento forzado (mejora crítica): {aceptados} trayectorias < mínimo {MIN_NUEVAS}.")
        if not seed_mode:
            # Replay acumulativo: comunidad = nuevas aceptadas + historial `curated/**`, con tope
            # `MAX_COMUNIDAD` (7000 por defecto). Se priorizan las nuevas y se muestrea el historial
            # de forma determinista para que el modelo evolucione sin olvidar lo aprendido.
            max_com = int(os.environ.get("MAX_COMUNIDAD", "7000"))
            nuevas_rows = []
            with (work / "data" / "nuevas_unicas.jsonl").open(encoding="utf-8") as fh:
                for line in fh:
                    if line.strip():
                        nuevas_rows.append(json.loads(line))
            history = []
            cur_dir = raw / "curated"
            if cur_dir.is_dir():
                for ruta in sorted(cur_dir.rglob("*.jsonl")):
                    with ruta.open(encoding="utf-8") as fh:
                        for line in fh:
                            if line.strip():
                                try:
                                    obj = json.loads(line)
                                except json.JSONDecodeError:
                                    continue
                                if isinstance(obj, dict) and isinstance(obj.get("messages"), list):
                                    history.append(obj)
            rng = random.Random(str(report.get("fecha", "replay")))
            if len(nuevas_rows) >= max_com:
                seleccion = rng.sample(nuevas_rows, max_com)
            else:
                vistos = {json.dumps(r.get("messages"), ensure_ascii=False, sort_keys=True) for r in nuevas_rows}
                hist_unicos = []
                for obj in history:
                    clave = json.dumps(obj.get("messages"), ensure_ascii=False, sort_keys=True)
                    if clave in vistos:
                        continue
                    vistos.add(clave)
                    hist_unicos.append(obj)
                rng.shuffle(hist_unicos)
                seleccion = nuevas_rows + hist_unicos[: max(0, max_com - len(nuevas_rows))]
            comunidad_path = work / "data" / "comunidad.jsonl"
            with comunidad_path.open("w", encoding="utf-8", newline="\n") as fh:
                for obj in seleccion:
                    fh.write(json.dumps({"messages": obj["messages"]}, ensure_ascii=False) + "\n")
            env["NUEVAS_PATH"] = str(comunidad_path)
            log(
                f"Replay acumulativo: {len(nuevas_rows)} nuevas + {max(0, len(seleccion) - len(nuevas_rows))} "
                f"historial = {len(seleccion)} comunidad (tope {max_com})"
            )
        log("Paso 2/3 · Entrenamiento Unsloth (1 época) + exportación GGUF")
        run([sys.executable, str(work / "scripts" / "2_entrenar.py")], env=env)
        info = json.loads((work / "data" / "entrenamiento.json").read_text(encoding="utf-8"))
        entrenado = bool(info.get("entrenado"))
        log("Entrenamiento: " + json.dumps({k: v for k, v in info.items() if k != "gguf"}, ensure_ascii=False))

    log("Paso 3/3 · Publicación del GGUF y actualización del estado")
    env["ENTRENADO"] = "1" if entrenado else "0"
    run([sys.executable, str(work / "scripts" / "3_publicar.py")], env=env)
    pub = work / "data" / "reporte_publicacion.json"
    version_publicada = version_previa
    if pub.is_file():
        try:
            datos_pub = json.loads(pub.read_text(encoding="utf-8"))
            version_publicada = datos_pub.get("version", version_previa)
            log("Publicación: " + json.dumps({k: datos_pub.get(k) for k in ("version", "version_anterior", "version_motivo", "eval_delta_score", "entrenado")}, ensure_ascii=False))
        except Exception as exc:  # noqa: BLE001
            log(f"Aviso: no se pudo leer reporte_publicacion.json ({exc})")

    api = HfApi(token=token)
    if entrenado and not seed_mode:
        try:
            nuevas_file = work / "data" / "nuevas_unicas.jsonl"
            if nuevas_file.is_file() and nuevas_file.stat().st_size > 0:
                remoto = f"curated/{time.strftime('%Y-%m-%d')}_{int(time.time())}.jsonl"
                api.upload_file(
                    path_or_fileobj=str(nuevas_file),
                    path_in_repo=remoto,
                    repo_id=DATASET_REPO,
                    repo_type="dataset",
                    commit_message=f"flywheel: historial curado acumulativo ({remoto})",
                )
                log(f"Historial curado actualizado en {remoto}")
        except Exception as exc:  # noqa: BLE001
            log(f"Aviso: no se pudo archivar el historial curado ({exc})")

    eval_report = out_dir / "eval_reporte.json"
    if eval_report.is_file():
        try:
            api.upload_file(
                path_or_fileobj=str(eval_report),
                path_in_repo="reports/eval_reporte_latest.json",
                repo_id=DATASET_REPO,
                repo_type="dataset",
                commit_message="flywheel: evaluación antes/después",
            )
            if entrenado:
                api.upload_file(
                    path_or_fileobj=str(eval_report),
                    path_in_repo="eval_reporte.json",
                    repo_id=MODEL_REPO,
                    repo_type="model",
                    commit_message="flywheel: evaluación antes/después",
                )
            datos = json.loads(eval_report.read_text(encoding="utf-8"))
            log("Evaluación: " + json.dumps(datos.get("delta", {}), ensure_ascii=False))
        except Exception as exc:  # noqa: BLE001
            log(f"Aviso: no se pudo subir eval_reporte.json ({exc})")
    log(f"Listo. Entrenado={entrenado}. Versión v{version_publicada}. Modelo destino: https://huggingface.co/{MODEL_REPO}")


if __name__ == "__main__":
    main()
