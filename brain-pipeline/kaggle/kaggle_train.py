"""Kitsune Power · Data Flywheel — runner semanal para Kaggle (GPU + Unsloth).

Ejecuta el ciclo completo dentro de una sesión de Kaggle con Internet y GPU:
  1) descarga scripts/base curada del dataset privado de Hugging Face,
  2) deduplica los aportes nuevos del inbox,
  3) entrena Kitsune 1.0 0.8B (70% nuevas únicas + 30% base curada) y exporta GGUF,
  4) publica el GGUF en el repo de modelo y actualiza el estado del dataset.

El token de Hugging Face se lee del secreto de Kaggle `HF_TOKEN`
(Add-ons → Secrets) o de la variable de entorno `HF_TOKEN`.

Sustituye `TU_USUARIO` en `HF_DATASET_REPO` / `HF_MODEL_REPO` (o define esas
variables en el notebook / kernel) por tu usuario u organización de Hugging Face.
"""
from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
import time
from pathlib import Path

DATASET_REPO = os.environ.get("HF_DATASET_REPO", "").strip() or "TU_USUARIO/kitsune-flywheel"
MODEL_REPO = os.environ.get("HF_MODEL_REPO", "").strip() or "TU_USUARIO/Kitsune-1.0-0.8B-GGUF"
BASE_MODEL = os.environ.get("BASE_MODEL", "unsloth/Qwen3.5-0.8B")
NOMBRE_GGUF = "Kitsune-1.0-0.8B-UD-Q4_K_XL.gguf"
SCRIPTS = ["comun.py", "1_deduplicar.py", "2_entrenar.py", "3_publicar.py"]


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

    from huggingface_hub import snapshot_download

    raw = Path("/kaggle/temp/kitsune-hf")
    if raw.exists():
        shutil.rmtree(raw)
    log("Descargando scripts y base curada desde el dataset privado…")
    snapshot_download(
        repo_id=DATASET_REPO,
        repo_type="dataset",
        local_dir=str(raw),
        token=token,
        allow_patterns=["base_curada.jsonl", "pipeline/**"],
    )

    work = Path("/kaggle/temp/kitsune-brain")
    if work.exists():
        shutil.rmtree(work)
    (work / "scripts").mkdir(parents=True)
    (work / "data").mkdir(parents=True)
    for name in SCRIPTS:
        shutil.copy2(raw / "pipeline" / "scripts" / name, work / "scripts" / name)
    shutil.copy2(raw / "base_curada.jsonl", work / "data" / "base_curada.jsonl")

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
            "BASE_CURADA": str(work / "data" / "base_curada.jsonl"),
            "OUT_DIR": str(out_dir),
            "NOMBRE_GGUF": NOMBRE_GGUF,
            "TOKENIZERS_PARALLELISM": "false",
            "PYTHONUNBUFFERED": "1",
        }
    )

    log("Paso 1/3 · Deduplicación (SHA-256 + similitud semántica > 85%)")
    run([sys.executable, str(work / "scripts" / "1_deduplicar.py")], env=env)
    report = json.loads((work / "data" / "reporte_dedup.json").read_text(encoding="utf-8"))
    log("Dedup: " + json.dumps(report, ensure_ascii=False))

    entrenado = False
    if report.get("aceptados", 0) > 0:
        log("Paso 2/3 · Entrenamiento Unsloth (1 época) + exportación GGUF")
        run([sys.executable, str(work / "scripts" / "2_entrenar.py")], env=env)
        info = json.loads((work / "data" / "entrenamiento.json").read_text(encoding="utf-8"))
        entrenado = bool(info.get("entrenado"))
        log("Entrenamiento: " + json.dumps({k: v for k, v in info.items() if k != "gguf"}, ensure_ascii=False))
    else:
        log("Sin trayectorias nuevas únicas: no se entrena esta semana.")

    log("Paso 3/3 · Publicación del GGUF y actualización del estado")
    env["ENTRENADO"] = "1" if entrenado else "0"
    run([sys.executable, str(work / "scripts" / "3_publicar.py")], env=env)
    log(f"Listo. Entrenado={entrenado}. Modelo destino: https://huggingface.co/{MODEL_REPO}")


if __name__ == "__main__":
    main()
