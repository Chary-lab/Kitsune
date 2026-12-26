"""Kitsune Power · Data Flywheel — runner semanal para Kaggle (GPU + Unsloth).

Ejecuta el ciclo completo dentro de una sesión de Kaggle con Internet y GPU:
  1) descarga scripts/base curada del dataset privado de Hugging Face,
  2) deduplica los aportes nuevos del inbox — o, si el dataset ya contiene el
     seed curado (`seed_10k.jsonl` + `base_curada_3k.jsonl`), lo usa directamente
     sin pasar por el dedup del inbox,
  3) entrena Kitsune 0.8B (70% nuevas + 30% base) y exporta GGUF,
  4) publica el GGUF en el repo de modelo y actualiza el estado del dataset.

En modo semanal exige al menos `MIN_NUEVAS` (1000 por defecto) trayectorias nuevas únicas; si no
las hay, conserva el inbox y no entrena. `FORZAR_ENTRENAMIENTO=1` permite una mejora crítica.
El modo seed (`KITSUNE_SEED_MODE=1`) es solo para la beta manual de 10k.

En modo seed evalúa la base antes y después del entrenamiento (`eval_set.jsonl`)
y sube el reporte comparativo a `reports/eval_reporte_latest.json` del dataset.

El token de Hugging Face se lee del secreto de Kaggle `HF_TOKEN`
(Add-ons → Secrets) o de la variable de entorno `HF_TOKEN`.

Guía de referencia obligatoria para entrenar Qwen3.5-0.8B con Unsloth:
`docs/ENTRENAMIENTO-UNSLOTH-QWEN3.5.md` (versiones, LoRA 16-bit, precisión, packing,
máscara de respuestas, longitudes y exportación GGUF).

Sustituye `TU_USUARIO` en `HF_DATASET_REPO` / `HF_MODEL_REPO` (o define esas
variables en el notebook / kernel) por tu usuario u organización de Hugging Face.
"""
from __future__ import annotations

import importlib.util
import json
import os
import random
import shutil
import subprocess
import sys
import time
from pathlib import Path

DATASET_REPO = os.environ.get("HF_DATASET_REPO", "").strip() or "TU_USUARIO/kitsune-flywheel"
# Identidad estable sin versión del repo/archivo del modelo: el SemVer vive en version.json.
REPO_MODELO = "Kitsune-0.8B-GGUF"
REPO_MODELO_LEGADO = "Kitsune-1.0-0.8B-GGUF"
ARCHIVO_GGUF = "Kitsune-0.8B-Q4_K_M.gguf"
ARCHIVO_GGUF_LEGADO = "Kitsune-1.0-0.8B-Q4_K_M.gguf"


def normalizar_repo_modelo(repo: str) -> str:
    valor = repo.strip()
    if valor.endswith("/" + REPO_MODELO_LEGADO):
        return valor[: -len(REPO_MODELO_LEGADO)] + REPO_MODELO
    return valor


MODEL_REPO = normalizar_repo_modelo(
    os.environ.get("HF_MODEL_REPO", "").strip() or "TU_USUARIO/Kitsune-0.8B-GGUF"
)
BASE_MODEL = os.environ.get("BASE_MODEL", "unsloth/Qwen3.5-0.8B")
NOMBRE_GGUF = ARCHIVO_GGUF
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
    # Versiones alineadas con el notebook oficial Qwen3.5-0.8B Vision de Unsloth:
    # Qwen3.5 EXIGE transformers v5 (v4 no funciona) y kernels Triton de Mamba.
    # trl==0.22.2 + tokenizers 0.22–0.23 + torchao>=0.16 son las parejas probadas.
    pkgs = [
        "unsloth",
        "unsloth_zoo",
        "trl==0.22.2",
        "transformers>=5.2,<6",
        "tokenizers>=0.22.0,<=0.23.0",
        "peft",
        "accelerate",
        "datasets",
        "sentence-transformers",
        "huggingface_hub>=0.26",
        "bitsandbytes",
        "sentencepiece",
        "protobuf",
        "gguf",
        "torchao>=0.16.0",
    ]
    run([sys.executable, "-m", "pip", "install", "-q", "--upgrade", *pkgs])
    # pillow/torchvision solo si faltan: evita que pip regrade/actualice el torch de Kaggle.
    faltan = [pkg for pkg, mod in (("pillow", "PIL"), ("torchvision", "torchvision")) if importlib.util.find_spec(mod) is None]
    if faltan:
        run([sys.executable, "-m", "pip", "install", "-q", *faltan], check=False)
    # xFormers acelera las filas empaquetadas en T4 (Unsloth); best-effort, no bloquea el kernel.
    run([sys.executable, "-m", "pip", "install", "-q", "xformers"], check=False)

    from importlib.metadata import PackageNotFoundError, version as pkg_version

    def version(pkg: str) -> str:
        try:
            return pkg_version(pkg)
        except PackageNotFoundError:
            return "?"

    log(
        "Versiones: "
        f"unsloth={version('unsloth')} unsloth_zoo={version('unsloth_zoo')} "
        f"transformers={version('transformers')} trl={version('trl')} "
        f"tokenizers={version('tokenizers')} torchao={version('torchao')}"
    )
    def transformers_major() -> int:
        try:
            return int(version("transformers").split(".")[0])
        except ValueError:
            return 0

    if transformers_major() < 5:
        log("transformers < 5 detectado; forzando actualización a v5 (requisito de Qwen3.5)…")
        run([sys.executable, "-m", "pip", "install", "-q", "--upgrade", "transformers>=5.2,<6"])
        if transformers_major() < 5:
            raise SystemExit(
                "Qwen3.5 requiere transformers v5 o superior; no se pudo actualizar "
                f"(versión actual: {version('transformers')})."
            )
    cli_unsloth = shutil.which("unsloth")
    if not cli_unsloth:
        candidato = Path(sys.executable).parent / "unsloth"
        cli_unsloth = str(candidato) if candidato.exists() else None
    if cli_unsloth:
        log("Instalando kernels de Unsloth (unsloth install-kernels)…")
        run([cli_unsloth, "install-kernels"], check=False)
    else:
        log("Aviso: CLI 'unsloth' no encontrado; se omiten los kernels precompilados (se compilan en runtime).")

    from huggingface_hub import HfApi, snapshot_download

    raw = Path("/kaggle/temp/kitsune-hf")
    if raw.exists():
        shutil.rmtree(raw)
    log("Descargando scripts, dataset semilla y evaluación desde el dataset privado…")
    patrones = ["base_curada.jsonl", "base_curada_*.jsonl", "eval_set.jsonl", "state/**", "curated/**", "pipeline/**"]
    if SEED_MODE:
        patrones.append("seed_*.jsonl")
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

    seed_15k = raw / "seed_15k.jsonl"
    base_4500 = raw / "base_curada_4500.jsonl"
    seed_10k = raw / "seed_10k.jsonl"
    base_3k = raw / "base_curada_3k.jsonl"
    eval_set = raw / "eval_set.jsonl"
    candidatos_seed: list[tuple[Path, Path]] = []
    seed_env = os.environ.get("KITSUNE_SEED_FILE", "").strip()
    base_env = os.environ.get("KITSUNE_BASE_SEED_FILE", "").strip()
    if seed_env:
        candidatos_seed.append((raw / seed_env, raw / base_env if base_env else raw / "base_curada_4500.jsonl"))
    # Manual 15k (recomendado) y, si no está, el seed histórico de 10k.
    candidatos_seed.extend([(seed_15k, base_4500), (seed_10k, base_3k)])
    seed_path: Path | None = None
    seed_base: Path | None = None
    if SEED_MODE:
        for s, b in candidatos_seed:
            if s.is_file() and s.stat().st_size > 0 and b.is_file() and b.stat().st_size > 0:
                seed_path, seed_base = s, b
                break
    seed_mode = seed_path is not None and seed_base is not None
    if SEED_MODE and not seed_mode:
        log("Aviso: KITSUNE_SEED_MODE=1 pero faltan seed_15k/base_curada_4500 o seed_10k/base_curada_3k; se usa modo semanal.")

    out_dir = Path("/kaggle/temp/kitsune-out")
    if out_dir.exists():
        shutil.rmtree(out_dir)
    env = os.environ.copy()
    # Qwen3.5-0.8B (LoRA 16-bit ~3 GB VRAM) entrena más rápido en una sola T4 que repartido
    # entre dos GPUs. Por defecto se fija la GPU 0; KITSUNE_ALL_GPUS=1 deja todas visibles.
    if os.environ.get("KITSUNE_ALL_GPUS", "0").strip().lower() not in {"1", "true", "yes", "si", "sí"}:
        env["CUDA_VISIBLE_DEVICES"] = os.environ.get("KITSUNE_CUDA_VISIBLE_DEVICES", "0")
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
            # Configuración Unsloth Qwen3.5-0.8B (docs/ENTRENAMIENTO-UNSLOTH-QWEN3.5.md).
            # Cualquiera de estas variables se puede sobrescribir desde el entorno de Kaggle.
            "MAX_LEN": os.environ.get("MAX_LEN", "2048"),
            "BATCH_SIZE": os.environ.get("BATCH_SIZE", "2"),
            "GRAD_ACC": os.environ.get("GRAD_ACC", "8"),
            "EPOCAS": os.environ.get("EPOCAS", "1"),
            "PROPORCION_BASE": os.environ.get("PROPORCION_BASE", "0.30"),
            "PROPORCION_GENERAL_MIN": os.environ.get("PROPORCION_GENERAL_MIN", "0.25"),
            "TOKENIZERS_PARALLELISM": "false",
            "PYTHONUNBUFFERED": "1",
        }
    )
    log(
        "Entrenamiento: GPU visible "
        f"{env.get('CUDA_VISIBLE_DEVICES', '(todas)')} · MAX_LEN={env['MAX_LEN']} · "
        f"batch={env['BATCH_SIZE']}×{env['GRAD_ACC']} · épocas={env['EPOCAS']}"
    )

    if seed_mode:
        dest_seed = work / "data" / seed_path.name
        shutil.copy2(seed_path, dest_seed)
        shutil.copy2(seed_base, work / "data" / "base_curada.jsonl")
        if eval_set.is_file():
            shutil.copy2(eval_set, work / "data" / "eval_set.jsonl")
        env.update(
            {
                "NUEVAS_PATH": str(dest_seed),
                "BASE_CURADA": str(work / "data" / "base_curada.jsonl"),
                "EVAL_BATCH": os.environ.get("EVAL_BATCH", "8"),
                "EVAL_MAX_NEW_TOKENS": os.environ.get("EVAL_MAX_NEW_TOKENS", "256"),
            }
        )
        if eval_set.is_file():
            env["EVAL_PATH"] = str(work / "data" / "eval_set.jsonl")
        report = {
            "modo": f"seed({seed_path.name} + {seed_base.name})",
            "aceptados": sum(1 for l in seed_path.open(encoding="utf-8") if l.strip()),
            "base": sum(1 for l in seed_base.open(encoding="utf-8") if l.strip()),
            "nota": "seed ya curado; se omite la deduplicación del inbox",
        }
        log("Modo seed: " + json.dumps(report, ensure_ascii=False))
    else:
        # Base curada preferente: 15k (base_curada_4500) > 3k > base histórica.
        base = next(
            (
                p
                for p in (base_4500, base_3k, raw / "base_curada.jsonl")
                if p.is_file() and p.stat().st_size > 0
            ),
            None,
        )
        if base is None:
            raise SystemExit(
                "Falta base_curada_4500.jsonl, base_curada_3k.jsonl o base_curada.jsonl en el dataset."
            )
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
    modelo_publicado = False
    if pub.is_file():
        try:
            datos_pub = json.loads(pub.read_text(encoding="utf-8"))
            version_publicada = datos_pub.get("version", version_previa)
            modelo_publicado = bool(datos_pub.get("entrenado"))
            log(
                "Publicación: "
                + json.dumps(
                    {
                        k: datos_pub.get(k)
                        for k in (
                            "version",
                            "version_anterior",
                            "version_motivo",
                            "eval_delta_score",
                            "entrenado",
                            "rechazado",
                            "rechazo_motivo",
                        )
                    },
                    ensure_ascii=False,
                )
            )
        except Exception as exc:  # noqa: BLE001
            log(f"Aviso: no se pudo leer reporte_publicacion.json ({exc})")

    api = HfApi(token=token)
    if entrenado and modelo_publicado and not seed_mode:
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
            if modelo_publicado:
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
