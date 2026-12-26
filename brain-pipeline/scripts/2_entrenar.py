#!/usr/bin/env python3
"""Paso 2 del Data Flywheel: entrena Kitsune 0.8B (Unsloth) con 70% nuevas + 30% base.

Guía obligatoria antes de cambiar hiperparámetros o el kernel:
``docs/ENTRENAMIENTO-UNSLOTH-QWEN3.5.md`` (consejos oficiales de Unsloth para Qwen3.5-0.8B).

- Mezcla: ``n_base = n_nuevas * (0.30 / 0.70)`` para que la base curada sea ~30% de la mezcla
  y evite el *Model Collapse*. Además se garantiza un **mínimo de ejemplos generales**
  (``PROPORCION_GENERAL_MIN=0.25``) para que el modelo no aprenda a llamar herramientas
  ante saludos o preguntas generales. Solo se entrenan tool_calls con JSON válido.
- Entrena SIEMPRE desde la base limpia ``unsloth/Qwen3.5-0.8B`` con LoRA 16-bit
  (Unsloth NO recomienda QLoRA 4-bit para Qwen3.5; ``QLORA=1`` queda solo como emergencia
  explícita), 1 época, pensamientos acotados.
- Mide las longitudes reales con el tokenizer, descarta ejemplos que no caben en ``MAX_LEN``,
  enmascara los prompts con ``train_on_responses_only`` y verifica que queden etiquetas.
- Exporta GGUF con el método pedido (q4_k_m, fallback UD-Q4_K_XL).
- Sin datos nuevos sale limpiamente con ``entrenado=false`` (el workflow omite entrenar/publicar).
"""
from __future__ import annotations

import argparse
import json
import math
import os
import random
import re
import shutil
import sys
from pathlib import Path

from comun import (
    ARCHIVO_GGUF,
    DATA,
    RAIZ,
    ahora_utc,
    cargar_json,
    env,
    escribir_jsonl,
    guardar_json,
    leer_jsonl,
    normalizar_archivo_modelo,
    publicar_github_output,
    trayectoria_valida,
)

_OPEN_THINK = "<" + "think" + ">"
_CLOSE_THINK = "<" + "/think" + ">"
THINK_CERRADO = re.compile(re.escape(_OPEN_THINK) + r"(.*?)" + re.escape(_CLOSE_THINK), re.DOTALL)
THINK_ABIERTO = re.compile(re.escape(_OPEN_THINK) + r"((?:(?!" + re.escape(_CLOSE_THINK) + r").)*)$", re.DOTALL)
TOOL_CALL_RE = re.compile(r"<tool_call>\s*(.*?)\s*</tool_call>", re.DOTALL)
SEP = "<<<FIN>>>"


def tool_calls_validos(messages: list[dict]) -> bool:
    """True si todos los ``<tool_call>`` de los turnos assistant tienen JSON válido."""
    for m in messages:
        if m.get("role") != "assistant":
            continue
        contenido = m.get("content", "")
        if "<tool_call>" not in contenido:
            continue
        bloques = TOOL_CALL_RE.findall(contenido)
        if len(bloques) != contenido.count("<tool_call>") or contenido.count("</tool_call>") != len(bloques):
            return False
        for raw in bloques:
            try:
                obj = json.loads(raw)
            except (json.JSONDecodeError, TypeError):
                return False
            if not (
                isinstance(obj, dict)
                and isinstance(obj.get("name"), str)
                and isinstance(obj.get("arguments"), dict)
            ):
                return False
    return True


def es_general(trayectoria: dict) -> bool:
    """Trayectoria de conversación/respuesta directa: ningún turno assistant llama herramientas."""
    return not any(
        "<tool_call>" in m.get("content", "")
        for m in trayectoria.get("messages", [])
        if m.get("role") == "assistant"
    )


def acotar_think(texto: str, max_chars: int = 1200) -> str:
    """Recorta bloques ``<think>`` demasiado largos y cierra los que quedaron abiertos."""

    def recorte(interior: str) -> str:
        interior = interior.strip()
        if len(interior) > max_chars:
            interior = interior[:max_chars].rstrip() + "…"
        return interior

    texto = THINK_CERRADO.sub(lambda m: f"<think>{recorte(m.group(1))}</think>", texto)
    return THINK_ABIERTO.sub(lambda m: f"<think>{recorte(m.group(1))}</think>", texto)


def _limpiar_mensajes(tr: dict, max_think_chars: int) -> dict:
    mensajes = []
    for m in tr["messages"]:
        contenido = m["content"]
        if m["role"] == "assistant":
            contenido = acotar_think(contenido, max_think_chars)
        mensajes.append({"role": m["role"], "content": contenido})
    return {"messages": mensajes}


def limpiar_trayectoria(obj, max_think_chars: int = 1200) -> dict | None:
    tr = trayectoria_valida(obj)
    if not tr or not tool_calls_validos(tr["messages"]):
        return None
    return _limpiar_mensajes(tr, max_think_chars)


def cargar_limpias(ruta: Path, max_think_chars: int) -> list[dict]:
    limpias = []
    invalidos = 0
    for obj in leer_jsonl(ruta):
        tr = trayectoria_valida(obj)
        if not tr:
            continue
        if not tool_calls_validos(tr["messages"]):
            invalidos += 1
            continue
        limpias.append(_limpiar_mensajes(tr, max_think_chars))
    if invalidos:
        print(
            f"[2/3] {Path(ruta).name}: {invalidos} trayectorias descartadas por tool_call JSON inválido.",
            flush=True,
        )
    return limpias


def mezclar(
    nuevas: list[dict],
    base: list[dict],
    proporcion_base: float,
    seed: int,
    proporcion_general_min: float = 0.25,
):
    """Mezcla 70/30 y garantiza un colchón mínimo de ejemplos generales (sin tools)."""
    rng = random.Random(seed)
    proporcion_base = min(max(proporcion_base, 0.0), 0.9)
    min_general = min(max(proporcion_general_min, 0.0), 0.6)
    if not nuevas:
        return [], 0, {"n_general": 0, "n_tool": 0, "proporcion_general": 0.0, "generales_extra": 0}
    muestra: list[dict] = []
    if base and proporcion_base > 0:
        n_base = int(round(len(nuevas) * proporcion_base / (1.0 - proporcion_base)))
        if len(base) >= n_base:
            muestra = rng.sample(base, n_base)
        else:
            muestra = [rng.choice(base) for _ in range(n_base)]
    mezcla = list(nuevas) + muestra
    rng.shuffle(mezcla)
    gen_actual = sum(1 for t in mezcla if es_general(t))
    generales_extra = 0
    if min_general > 0 and gen_actual / max(1, len(mezcla)) < min_general:
        delta = math.ceil((min_general * len(mezcla) - gen_actual) / (1.0 - min_general))
        pool_base = [t for t in base if es_general(t)]
        pool_nuevas = [t for t in nuevas if es_general(t)]
        pool = pool_base or pool_nuevas
        if not pool:
            raise RuntimeError(
                "La mezcla no tiene ejemplos generales (sin <tool_call>) y no se puede alcanzar "
                f"PROPORCION_GENERAL_MIN={min_general:.0%}. Regenera la base con "
                "brain-pipeline/scripts/generar_seed_10k.py (incluye la familia general_chat) "
                "y súbela al dataset; o define PERMITIR_SIN_GENERAL=1 para forzar (no recomendado)."
            )
        claves = {json.dumps(t, ensure_ascii=False, sort_keys=True) for t in mezcla}
        candidatos = [
            t for t in pool if json.dumps(t, ensure_ascii=False, sort_keys=True) not in claves
        ]
        extra: list[dict] = []
        for _ in range(delta):
            if candidatos:
                extra.append(candidatos.pop(rng.randrange(len(candidatos))))
            else:
                extra.append(rng.choice(pool))
        mezcla.extend(extra)
        rng.shuffle(mezcla)
        generales_extra = len(extra)
        if pool is pool_base:
            muestra.extend(extra)
    n_general = sum(1 for t in mezcla if es_general(t))
    info = {
        "n_general": n_general,
        "n_tool": len(mezcla) - n_general,
        "proporcion_general": round(n_general / max(1, len(mezcla)), 4),
        "generales_extra": generales_extra,
    }
    return mezcla, len(muestra), info


def chatml_manual(messages: list[dict]) -> str:
    piezas = [f"<|im_start|>{m['role']}\n{m['content']}<|im_end|>\n" for m in messages]
    return "".join(piezas)


def formatear(tokenizer, messages: list[dict]) -> str:
    """Formatea una trayectoria para Qwen3.5 conservando el pensamiento.

    Los resultados de herramientas se guardan en las trayectorias como rol ``user``
    (`[Resultado de la herramienta ...]`), pero al formatear se convierten a rol
    ``tool``: así la plantilla de Qwen3.5 los envuelve en ``<tool_response>`` y
    conserva el bloque ``…`` de TODOS los turnos del bucle de herramientas (igual
    que en inferencia). Si se dejaran como ``user``, la plantilla interpretaría
    cada resultado como una consulta nueva y borraría el pensamiento anterior.
    """
    adaptados: list[dict] = []
    for m in messages:
        if m["role"] == "user" and m["content"].startswith("[Resultado de la herramienta `"):
            adaptados.append({"role": "tool", "content": m["content"]})
        else:
            adaptados.append({"role": m["role"], "content": m["content"]})
    try:
        # Qwen3.5 Small trae el pensamiento desactivado por defecto; hay que pedirlo
        # explícitamente para conservar los bloques `…` en las respuestas de entrenamiento.
        try:
            texto = tokenizer.apply_chat_template(
                adaptados, tokenize=False, add_generation_prompt=False, enable_thinking=True
            )
        except TypeError:
            texto = tokenizer.apply_chat_template(adaptados, tokenize=False, add_generation_prompt=False)
        if texto and texto.strip():
            return texto.replace(SEP, "")
    except Exception as exc:  # plantilla ausente o incompatible con algún rol
        print(f"[2/3] Aviso: apply_chat_template falló ({exc}); usando ChatML manual.", flush=True)
    return chatml_manual(messages)


def exportar_gguf(model, tokenizer, out_dir: Path, metodos: list[str]):
    """Prueba métodos de cuantización en orden y devuelve (archivos_gguf, metodo)."""
    export_root = out_dir / "export"
    ultimo_error = None
    for indice, metodo in enumerate(metodos):
        destino = export_root / f"{indice}_{re.sub(r'[^A-Za-z0-9]+', '_', metodo)}"
        if destino.exists():
            shutil.rmtree(destino)
        destino.mkdir(parents=True, exist_ok=True)
        try:
            model.save_pretrained_gguf(str(destino), tokenizer, quantization_method=metodo)
        except Exception as exc:
            ultimo_error = exc
            print(f"[2/3] No se pudo exportar GGUF con {metodo!r}: {exc}", flush=True)
            continue
        # Unsloth puede escribir en `destino` o en una carpeta hermana `<destino>_gguf`
        # (p. ej. 1_q4_k_m_gguf/), a veces con un `*-mmproj.gguf` adicional.
        ggufs = sorted(
            p
            for p in export_root.rglob("*.gguf")
            if p.parent == destino or p.parent.name.startswith(destino.name)
        )
        if ggufs:
            return ggufs, metodo
        ultimo_error = RuntimeError(f"{metodo} no produjo archivos .gguf")
        print(f"[2/3] {ultimo_error}", flush=True)
    raise RuntimeError(f"No se pudo exportar ningún GGUF ({metodos}): {ultimo_error}")


def publicar_ggufs(ggufs: list[Path], out_dir: Path, nombre_gguf: str) -> list[Path]:
    """Copia el GGUF principal (el mayor) con el nombre canónico y conserva los extras
    (p. ej. el `mmproj` de visión de Qwen3.5) con un nombre estable; el principal va primero."""
    final = out_dir / "gguf"
    if final.exists():
        shutil.rmtree(final)
    final.mkdir(parents=True, exist_ok=True)
    principal = max(ggufs, key=lambda g: g.stat().st_size)
    destino_principal = final / nombre_gguf
    shutil.copy2(principal, destino_principal)
    destinos = [destino_principal]
    for g in ggufs:
        if g == principal:
            continue
        nombre = g.name
        if "mmproj" in nombre.lower():
            nombre = Path(nombre_gguf).stem + "-mmproj-F16.gguf"
        destino = final / nombre
        shutil.copy2(g, destino)
        destinos.append(destino)
    return destinos


def _version_instalada(paquete: str) -> str | None:
    try:
        from importlib.metadata import version

        return version(paquete)
    except Exception:  # noqa: BLE001
        return None


def _stats_longitud(tokenizer, textos: list[str], max_len: int) -> tuple[list[int], dict]:
    """Mide tokens reales y devuelve los índices que caben en ``max_len`` (guía Unsloth).

    Qwen3.5 es un VLM unificado: ``FastLanguageModel`` puede devolver un procesador
    multimodal; se usa su tokenizer de texto para contar.
    """
    tok = getattr(tokenizer, "tokenizer", tokenizer)
    longitudes: list[int] = []
    for texto in textos:
        try:
            ids = tok(texto, add_special_tokens=False)["input_ids"]
            longitudes.append(len(ids))
        except Exception:  # noqa: BLE001
            longitudes.append(max(1, len(texto) // 4))
    ordenadas = sorted(longitudes)

    def percentil(p: float) -> int:
        if not ordenadas:
            return 0
        return ordenadas[min(len(ordenadas) - 1, int(p * (len(ordenadas) - 1)))]

    indices_ok = [i for i, n in enumerate(longitudes) if n <= max_len]
    stats = {
        "n": len(longitudes),
        "max_len": max_len,
        "p50": percentil(0.50),
        "p95": percentil(0.95),
        "max": ordenadas[-1] if ordenadas else 0,
        "dentro": len(indices_ok),
        "descartados": len(longitudes) - len(indices_ok),
    }
    return indices_ok, stats


def _verificar_mascara(trainer, tokenizer) -> dict:
    """Verifica que ``train_on_responses_only`` dejó tokens de respuesta que aprender.

    Un fallo típico de plantilla deja todas las etiquetas en ``-100`` (loss 0/NaN desde el
    paso 1). Mejor detectarlo antes de gastar GPU.
    """
    try:
        fila = trainer.train_dataset[0]
        labels = fila.get("labels") if isinstance(fila, dict) else None
        if labels is None:
            return {"ok": False, "motivo": "el dataset no tiene columna labels"}
        utiles = [int(t) for t in labels if int(t) != -100]
        if not utiles:
            raise RuntimeError(
                "Todas las etiquetas están en -100: los marcadores de train_on_responses_only "
                "no coinciden con la plantilla de Qwen3.5."
            )
        fuera = getattr(tokenizer, "tokenizer", tokenizer)
        muestra = fuera.decode(utiles[:80], skip_special_tokens=False)
        print(
            f"[2/3] Máscara OK: {len(utiles)}/{len(labels)} tokens de respuesta en la fila 0; "
            f"muestra: {muestra[:120]!r}",
            flush=True,
        )
        return {
            "ok": True,
            "tokens_aprendidos_fila0": len(utiles),
            "tokens_fila0": len(labels),
            "muestra": muestra[:240],
        }
    except RuntimeError:
        raise
    except Exception as exc:  # noqa: BLE001
        print(f"[2/3] Aviso: no se pudo verificar la máscara de etiquetas ({exc}).", flush=True)
        return {"ok": False, "motivo": str(exc)}


def entrenar(args, mezcla: list[dict], out_dir: Path, n_nuevas: int, n_base: int) -> dict:
    import torch
    from datasets import Dataset
    from trl import SFTConfig, SFTTrainer
    from unsloth import FastLanguageModel
    from unsloth.chat_templates import train_on_responses_only

    print(f"[2/3] Cargando base limpia {args.modelo_base} (CUDA={torch.cuda.is_available()})…", flush=True)
    # Unsloth recomienda LoRA en 16-bit (bf16/fp16) para Qwen3.5 y desaconseja QLoRA 4-bit
    # (incluso en modelos densos) por diferencias de cuantización mayores de lo normal.
    # Con 0.8B el LoRA 16-bit usa ~3 GB de VRAM, así que cabe de sobra en una T4.
    # `QLORA=1` queda solo como emergencia explícita; por defecto NO hay fallback silencioso.
    usar_qlora = (env("QLORA", "0") or "0").strip().lower() in {"1", "true", "yes", "si", "sí"}
    if usar_qlora:
        print(
            "[2/3] Aviso: QLORA=1 fuerza 4-bit; Unsloth NO recomienda QLoRA para Qwen3.5.",
            flush=True,
        )
        model, tokenizer = FastLanguageModel.from_pretrained(
            model_name=args.modelo_base,
            max_seq_length=args.max_len,
            dtype=None,
            load_in_4bit=True,
            use_gradient_checkpointing="unsloth",
        )
    else:
        cargado_16 = False
        ultimo_error: Exception | None = None
        for extra in (
            {"load_in_4bit": False, "load_in_16bit": True, "full_finetuning": False},
            {"load_in_4bit": False, "load_in_16bit": True},
            {"load_in_4bit": False},
        ):
            try:
                model, tokenizer = FastLanguageModel.from_pretrained(
                    model_name=args.modelo_base,
                    max_seq_length=args.max_len,
                    dtype=None,
                    use_gradient_checkpointing="unsloth",
                    **extra,
                )
                cargado_16 = True
                print(
                    f"[2/3] Base cargada en 16-bit (LoRA recomendado para Qwen3.5) con {extra}.",
                    flush=True,
                )
                break
            except Exception as exc:  # noqa: BLE001
                ultimo_error = exc
                print(f"[2/3] Aviso: intento 16-bit {extra} falló ({exc}).", flush=True)
        if not cargado_16:
            raise RuntimeError(
                "No se pudo cargar Qwen3.5-0.8B en 16-bit LoRA. Unsloth desaconseja QLoRA 4-bit "
                "para Qwen3.5: usa una GPU con más VRAM o define QLORA=1 solo como emergencia. "
                f"Último error: {ultimo_error}"
            )
    if tokenizer.pad_token is None:
        tokenizer.pad_token = tokenizer.eos_token

    eval_path = env("EVAL_PATH", "") or ""
    eval_antes = None
    max_eval_tokens = int(env("EVAL_MAX_NEW_TOKENS", "256"))
    eval_limite = int(env("EVAL_LIMITE", "0")) or None
    eval_batch = int(env("EVAL_BATCH", "8"))
    if eval_path and Path(eval_path).is_file():
        try:
            import evaluar as evalmod

            print(f"[2/3] Evaluación ANTES del entrenamiento ({eval_path})…", flush=True)
            try:
                FastLanguageModel.for_inference(model)
            except Exception:
                pass
            eval_antes = evalmod.evaluar_modelo(
                model, tokenizer, eval_path, max_eval_tokens, eval_limite, "antes", eval_batch
            )
            guardar_json(out_dir / "eval_antes.json", eval_antes)
            print(
                "[2/3] Evaluación antes: "
                + json.dumps({k: v for k, v in eval_antes.items() if k != "detalles"}, ensure_ascii=False),
                flush=True,
            )
            try:
                FastLanguageModel.for_training(model)
            except Exception:
                pass
        except Exception as exc:
            print(f"[2/3] Aviso: evaluación previa falló ({exc}); se continúa sin benchmark.", flush=True)
            eval_antes = None

    textos = [formatear(tokenizer, tr["messages"]) for tr in mezcla]
    indices_ok, stats_len = _stats_longitud(tokenizer, textos, args.max_len)
    print(
        "[2/3] Longitudes reales (tokens): "
        f"p50={stats_len['p50']} p95={stats_len['p95']} max={stats_len['max']} | "
        f"MAX_LEN={args.max_len} → {stats_len['dentro']}/{stats_len['n']} ejemplos caben "
        f"({stats_len['descartados']} descartados)",
        flush=True,
    )
    guardar_json(out_dir / "longitudes.json", stats_len)
    if not indices_ok:
        raise RuntimeError(
            f"Ningún ejemplo cabe en MAX_LEN={args.max_len} (max real={stats_len['max']} tokens). "
            f"Sube MAX_LEN a {max(stats_len['max'], args.max_len * 2)} o revisa los datos."
        )
    if stats_len["descartados"] and stats_len["descartados"] / max(1, stats_len["n"]) > 0.05:
        print(
            f"[2/3] Aviso: {stats_len['descartados']} ejemplos ({stats_len['descartados'] / stats_len['n']:.1%}) "
            f"superan MAX_LEN={args.max_len}; se descartan para no cortar respuestas. "
            f"Sube MAX_LEN si son importantes.",
            flush=True,
        )
    if stats_len["descartados"]:
        textos = [textos[i] for i in indices_ok]
    escribir_jsonl(DATA / "train_mix.jsonl", [{"text": t} for t in textos])
    dataset = Dataset.from_list([{"text": t} for t in textos])

    objetivos = [t.strip() for t in env("LORA_TARGETS", "q_proj,k_proj,v_proj,o_proj,gate_proj,up_proj,down_proj").split(",") if t.strip()]
    lora_r = int(env("LORA_R", "16"))
    lora_alpha = int(env("LORA_ALPHA", "16"))
    lora_dropout = float(env("LORA_DROPOUT", "0.0"))
    comunes = dict(
        r=lora_r,
        lora_alpha=lora_alpha,
        lora_dropout=lora_dropout,
        bias="none",
        use_rslora=(env("USE_RSLORA", "0") or "0").strip().lower() in {"1", "true", "yes", "si", "sí"},
        loftq_config=None,
        use_gradient_checkpointing="unsloth",
        random_state=args.seed,
    )
    try:
        model = FastLanguageModel.get_peft_model(model, target_modules=objetivos, **comunes)
    except Exception as exc:
        print(f"[2/3] target_modules={objetivos} no válidos ({exc}); usando 'all-linear'.", flush=True)
        model = FastLanguageModel.get_peft_model(model, target_modules="all-linear", **comunes)

    batch = int(env("BATCH_SIZE", "2"))
    grad_acc = int(env("GRAD_ACC", "8"))
    epocas = float(env("EPOCAS", "1"))
    lr = float(env("LEARNING_RATE", "2e-4"))
    weight_decay = float(env("WEIGHT_DECAY", "0.01"))
    lr_scheduler = env("LR_SCHEDULER", "linear") or "linear"
    pasos_estimados = max(1, math.ceil(len(textos) / max(1, batch * grad_acc)) * max(1, int(math.ceil(epocas))))
    warmup_default = max(5, round(0.05 * pasos_estimados))
    warmup_steps = int(env("WARMUP_STEPS", str(warmup_default)) or warmup_default)

    # Precisión: bf16 en Ampere+, fp16 en T4/Turing (auto), fp32 como escape ante NaN.
    precision = (env("PRECISION", "auto") or "auto").strip().lower()
    soporta_bf16 = bool(torch.cuda.is_available() and torch.cuda.is_bf16_supported())
    if precision == "auto":
        usar_bf16 = soporta_bf16
        usar_fp16 = bool(torch.cuda.is_available() and not soporta_bf16)
    elif precision == "bf16":
        if not soporta_bf16:
            raise SystemExit("PRECISION=bf16 no está soportado por esta GPU (T4 usa fp16 o fp32).")
        usar_bf16, usar_fp16 = True, False
    elif precision in {"fp16", "float16"}:
        usar_bf16, usar_fp16 = False, bool(torch.cuda.is_available())
    elif precision in {"fp32", "float32"}:
        usar_bf16, usar_fp16 = False, False
    else:
        raise SystemExit(f"PRECISION={precision!r} no válida (auto|bf16|fp16|fp32).")
    precision_txt = "bf16" if usar_bf16 else ("fp16" if usar_fp16 else "fp32")

    opciones = dict(
        dataset_text_field="text",
        bf16=usar_bf16,
        fp16=usar_fp16,
        tf32=bool(soporta_bf16 and torch.cuda.is_available()),
        per_device_train_batch_size=batch,
        gradient_accumulation_steps=grad_acc,
        warmup_steps=warmup_steps,
        num_train_epochs=epocas,
        learning_rate=lr,
        logging_steps=int(env("LOGGING_STEPS", "5")),
        optim="adamw_8bit" if torch.cuda.is_available() else "adamw_torch",
        weight_decay=weight_decay,
        lr_scheduler_type=lr_scheduler,
        seed=args.seed,
        output_dir=str(out_dir / "checkpoints"),
        report_to="none",
        save_strategy="no",
        dataset_num_proc=1,
    )
    # Packing: si PACKING no está definido, Unsloth elige automáticamente (packing o
    # padding-free) según modelo/GPU/dataset; no lo forzamos a False (guía oficial).
    packing_env = (env("PACKING", "") or "").strip().lower()
    if packing_env in {"1", "true", "yes", "si", "sí"}:
        opciones["packing"] = True
    elif packing_env in {"0", "false", "no"}:
        opciones["packing"] = False
    max_steps = int(env("MAX_PASOS", "-1"))
    if max_steps > 0:
        opciones["max_steps"] = max_steps
    try:
        sft_args = SFTConfig(max_seq_length=args.max_len, **opciones)
    except TypeError:
        sft_args = SFTConfig(max_length=args.max_len, **opciones)

    try:
        trainer = SFTTrainer(model=model, processing_class=tokenizer, train_dataset=dataset, args=sft_args)
    except TypeError:
        trainer = SFTTrainer(model=model, tokenizer=tokenizer, train_dataset=dataset, args=sft_args)
    try:
        trainer = train_on_responses_only(
            trainer,
            instruction_part="<|im_start|>user\n",
            response_part="<|im_start|>assistant\n",
        )
    except Exception as exc:
        print(f"[2/3] Aviso: no se pudo enmascarar el prompt ({exc}); se entrena la secuencia completa.", flush=True)
    mask_info = _verificar_mascara(trainer, tokenizer)

    print(
        f"[2/3] Entrenando {len(textos)} trayectorias ({n_nuevas} nuevas + {n_base} base) | "
        f"{precision_txt} · batch {batch}×{grad_acc} (efectivo {batch * grad_acc}) · "
        f"lr {lr:g} · warmup {warmup_steps}/{pasos_estimados} pasos · "
        f"packing={packing_env or 'auto'} · LoRA r={lora_r} alpha={lora_alpha}…",
        flush=True,
    )
    trainer.train()

    if eval_antes is not None and eval_path and Path(eval_path).is_file():
        try:
            import evaluar as evalmod

            print("[2/3] Evaluación DESPUÉS del entrenamiento…", flush=True)
            try:
                FastLanguageModel.for_inference(model)
            except Exception:
                pass
            eval_despues = evalmod.evaluar_modelo(
                model, tokenizer, eval_path, max_eval_tokens, eval_limite, "despues", eval_batch
            )
            guardar_json(out_dir / "eval_despues.json", eval_despues)
            reporte = evalmod.comparar(eval_antes, eval_despues)
            reporte["fecha_utc"] = ahora_utc()
            reporte["n_eval"] = eval_despues.get("n_coding", 0) + eval_despues.get("n_general", 0)
            reporte["antes_detalle"] = {k: v for k, v in eval_antes.items() if k != "detalles"}
            reporte["despues_detalle"] = {k: v for k, v in eval_despues.items() if k != "detalles"}
            guardar_json(out_dir / "eval_reporte.json", reporte)
            evalmod.imprimir_comparativa(reporte)
            try:
                FastLanguageModel.for_training(model)
            except Exception:
                pass
        except Exception as exc:
            print(f"[2/3] Aviso: evaluación posterior falló ({exc}).", flush=True)

    lora_dir = out_dir / "lora"
    lora_dir.mkdir(parents=True, exist_ok=True)
    trainer.save_model(str(lora_dir))
    tokenizer.save_pretrained(str(lora_dir))

    metodos = [m.strip() for m in env("GGUF_METHODS", "q4_k_m,UD-Q4_K_XL").split(",") if m.strip()]
    ggufs, metodo = exportar_gguf(model, tokenizer, out_dir, metodos)
    nombre_env = env("NOMBRE_GGUF", ARCHIVO_GGUF)
    nombre_gguf = normalizar_archivo_modelo(nombre_env) or ARCHIVO_GGUF
    destinos = publicar_ggufs(ggufs, out_dir, nombre_gguf)
    shutil.rmtree(out_dir / "export", ignore_errors=True)

    import hashlib

    sha = hashlib.sha256(destinos[0].read_bytes()).hexdigest()
    meta = {
        "base_model": args.modelo_base,
        "fecha_utc": ahora_utc(),
        "formato": "chat-jsonl",
        "archivo_gguf": destinos[0].name,
        "archivos": [d.name for d in destinos],
        "sha256": sha,
        "metodo_cuantizacion": metodo,
        "epochs": epocas,
        "n_nuevas": n_nuevas,
        "n_base": n_base,
        "n_total": len(mezcla),
        "n_general": sum(1 for t in mezcla if es_general(t)),
        "proporcion_general": round(sum(1 for t in mezcla if es_general(t)) / max(1, len(mezcla)), 4),
        "n_entrenados": len(textos),
        "n_descartados_por_longitud": stats_len["descartados"],
        "max_len": args.max_len,
        "longitudes": stats_len,
        "max_think_chars": args.max_think_chars,
        "seed": args.seed,
        "precision": precision_txt,
        "lora_r": lora_r,
        "lora_alpha": lora_alpha,
        "lora_dropout": lora_dropout,
        "lora_targets": objetivos,
        "batch_size": batch,
        "grad_acc": grad_acc,
        "learning_rate": lr,
        "weight_decay": weight_decay,
        "lr_scheduler": lr_scheduler,
        "warmup_steps": warmup_steps,
        "packing": packing_env or "auto",
        "mascara": mask_info,
        "versiones": {
            "torch": getattr(torch, "__version__", None),
            "transformers": _version_instalada("transformers"),
            "unsloth": _version_instalada("unsloth"),
            "unsloth_zoo": _version_instalada("unsloth_zoo"),
            "trl": _version_instalada("trl"),
            "peft": _version_instalada("peft"),
        },
    }
    guardar_json(out_dir / "gguf" / "flywheel_meta.json", meta)
    return meta


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--sin-gpu", action="store_true", help="Solo construye y valida la mezcla (sin Unsloth ni GPU)")
    args_cli = ap.parse_args()

    nuevas_path = Path(env("NUEVAS_PATH", str(DATA / "nuevas_unicas.jsonl")))
    base_path = Path(env("BASE_CURADA", str(DATA / "base_curada.jsonl")))
    out_dir = Path(env("OUT_DIR", str(RAIZ / "out")))
    args = argparse.Namespace(
        modelo_base=env("BASE_MODEL", "unsloth/Qwen3.5-0.8B"),
        max_len=int(env("MAX_LEN", "2048")),
        max_think_chars=int(env("MAX_THINK_CHARS", "1200")),
        seed=int(env("SEED", "3407")),
        sin_gpu=args_cli.sin_gpu,
    )
    proporcion_base = float(env("PROPORCION_BASE", "0.30"))
    permitir_sin_general = (env("PERMITIR_SIN_GENERAL", "0") or "0").strip().lower() in {
        "1",
        "true",
        "yes",
        "si",
        "sí",
    }
    proporcion_general_min = 0.0 if permitir_sin_general else float(env("PROPORCION_GENERAL_MIN", "0.25"))

    nuevas = cargar_limpias(nuevas_path, args.max_think_chars)
    base = cargar_limpias(base_path, args.max_think_chars)
    min_nuevas = int(env("MIN_NUEVAS", "1000"))
    forzar = (env("FORZAR_ENTRENAMIENTO", "0") or "").strip().lower() in {
        "1",
        "true",
        "yes",
        "si",
        "sí",
    }
    if nuevas and len(nuevas) < min_nuevas and not forzar:
        motivo = (
            f"solo {len(nuevas)} trayectorias nuevas (< mínimo {min_nuevas}); "
            "se conserva el inbox para acumular en la próxima semana"
        )
        guardar_json(
            DATA / "entrenamiento.json",
            {
                "entrenado": False,
                "fecha": ahora_utc(),
                "motivo": motivo,
                "n_nuevas": len(nuevas),
                "n_base": 0,
                "min_nuevas": min_nuevas,
            },
        )
        publicar_github_output(entrenado="0")
        print(f"[2/3] {motivo}. No se entrena todavía.", flush=True)
        return
    try:
        mezcla, n_base, info_mezcla = mezclar(
            nuevas, base, proporcion_base, args.seed, proporcion_general_min
        )
    except RuntimeError as exc:
        guardar_json(
            DATA / "entrenamiento.json",
            {
                "entrenado": False,
                "fecha": ahora_utc(),
                "motivo": str(exc),
                "n_nuevas": len(nuevas),
                "n_base": len(base),
            },
        )
        publicar_github_output(entrenado="0")
        raise SystemExit(f"[2/3] {exc}") from exc
    if not mezcla:
        guardar_json(
            DATA / "entrenamiento.json",
            {"entrenado": False, "fecha": ahora_utc(), "motivo": "sin trayectorias nuevas únicas", "n_nuevas": 0, "n_base": 0},
        )
        publicar_github_output(entrenado="0")
        print("[2/3] Sin trayectorias nuevas únicas: no se entrena esta semana.")
        return

    print(
        f"[2/3] Mezcla lista: {len(nuevas)} nuevas + {n_base} base curada = {len(mezcla)} "
        f"({n_base / len(mezcla):.0%} base) · generales {info_mezcla['n_general']} "
        f"({info_mezcla['proporcion_general']:.1%}) · tools {info_mezcla['n_tool']}"
        + (
            f" · +{info_mezcla['generales_extra']} generales extra"
            if info_mezcla.get("generales_extra")
            else ""
        ),
        flush=True,
    )
    if args.sin_gpu:
        out_dir.mkdir(parents=True, exist_ok=True)
        escribir_jsonl(out_dir / "mezcla_preview.jsonl", [{"messages": tr["messages"]} for tr in mezcla[:50]])
        guardar_json(
            DATA / "entrenamiento.json",
            {
                "entrenado": False,
                "fecha": ahora_utc(),
                "motivo": "modo --sin-gpu (validación de mezcla)",
                "n_nuevas": len(nuevas),
                "n_base": n_base,
                "n_total": len(mezcla),
                "mezcla": info_mezcla,
            },
        )
        publicar_github_output(entrenado="0")
        return

    out_dir.mkdir(parents=True, exist_ok=True)
    meta = entrenar(args, mezcla, out_dir, len(nuevas), n_base)
    guardar_json(
        DATA / "entrenamiento.json",
        {
            "entrenado": True,
            "fecha": ahora_utc(),
            "n_nuevas": len(nuevas),
            "n_base": n_base,
            "n_total": len(mezcla),
            "mezcla": info_mezcla,
            "gguf": meta,
        },
    )
    publicar_github_output(entrenado="1")
    print(f"[2/3] Entrenamiento y exportación GGUF listos: {meta['archivo_gguf']} ({meta['metodo_cuantizacion']}, sha256={meta['sha256'][:12]}…)")


if __name__ == "__main__":
    try:
        main()
    except KeyboardInterrupt:
        sys.exit(130)
