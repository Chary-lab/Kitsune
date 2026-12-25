#!/usr/bin/env python3
"""Paso 2 del Data Flywheel: entrena Kitsune 1.0 0.8B (Unsloth) con 70% nuevas + 30% base.

- Mezcla: ``n_base = n_nuevas * (0.30 / 0.70)`` para que la base curada sea ~30% de la mezcla
  y evite el *Model Collapse*.
- Entrena SIEMPRE desde la base limpia ``unsloth/Qwen3.5-0.8B`` (LoRA 16-bit recomendado
  para Qwen3.5, con fallback a QLoRA 4-bit, 1 época, pensamientos acotados) y exporta GGUF
  con el método pedido (q4_k_m, fallback UD-Q4_K_XL).
- Sin datos nuevos sale limpiamente con ``entrenado=false`` (el workflow omite entrenar/publicar).
"""
from __future__ import annotations

import argparse
import json
import os
import random
import re
import shutil
import sys
from pathlib import Path

from comun import (
    DATA,
    RAIZ,
    ahora_utc,
    cargar_json,
    env,
    escribir_jsonl,
    guardar_json,
    leer_jsonl,
    publicar_github_output,
    trayectoria_valida,
)

_OPEN_THINK = "<" + "think" + ">"
_CLOSE_THINK = "<" + "/think" + ">"
THINK_CERRADO = re.compile(re.escape(_OPEN_THINK) + r"(.*?)" + re.escape(_CLOSE_THINK), re.DOTALL)
THINK_ABIERTO = re.compile(re.escape(_OPEN_THINK) + r"((?:(?!" + re.escape(_CLOSE_THINK) + r").)*)$", re.DOTALL)
SEP = "<<<FIN>>>"


def acotar_think(texto: str, max_chars: int = 1200) -> str:
    """Recorta bloques ``<think>`` demasiado largos y cierra los que quedaron abiertos."""

    def recorte(interior: str) -> str:
        interior = interior.strip()
        if len(interior) > max_chars:
            interior = interior[:max_chars].rstrip() + "…"
        return interior

    texto = THINK_CERRADO.sub(lambda m: f"<think>{recorte(m.group(1))}</think>", texto)
    return THINK_ABIERTO.sub(lambda m: f"<think>{recorte(m.group(1))}</think>", texto)


def limpiar_trayectoria(obj, max_think_chars: int = 1200) -> dict | None:
    tr = trayectoria_valida(obj)
    if not tr:
        return None
    mensajes = []
    for m in tr["messages"]:
        contenido = m["content"]
        if m["role"] == "assistant":
            contenido = acotar_think(contenido, max_think_chars)
        mensajes.append({"role": m["role"], "content": contenido})
    return {"messages": mensajes}


def cargar_limpias(ruta: Path, max_think_chars: int) -> list[dict]:
    limpias = []
    for obj in leer_jsonl(ruta):
        tr = limpiar_trayectoria(obj, max_think_chars)
        if tr:
            limpias.append(tr)
    return limpias


def mezclar(nuevas: list[dict], base: list[dict], proporcion_base: float, seed: int):
    rng = random.Random(seed)
    proporcion_base = min(max(proporcion_base, 0.0), 0.9)
    if not nuevas:
        return [], 0
    if not base or proporcion_base == 0:
        mezcla = list(nuevas)
        rng.shuffle(mezcla)
        return mezcla, 0
    n_base = int(round(len(nuevas) * proporcion_base / (1.0 - proporcion_base)))
    if len(base) >= n_base:
        muestra = rng.sample(base, n_base)
    else:
        muestra = [rng.choice(base) for _ in range(n_base)]
    mezcla = list(nuevas) + muestra
    rng.shuffle(mezcla)
    return mezcla, len(muestra)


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


def entrenar(args, mezcla: list[dict], out_dir: Path, n_nuevas: int, n_base: int) -> dict:
    import torch
    from datasets import Dataset
    from trl import SFTConfig, SFTTrainer
    from unsloth import FastLanguageModel
    from unsloth.chat_templates import train_on_responses_only

    print(f"[2/3] Cargando base limpia {args.modelo_base} (CUDA={torch.cuda.is_available()})…", flush=True)
    # Unsloth recomienda LoRA en 16-bit (bf16/fp16) para Qwen3.5: el QLoRA 4-bit introduce
    # diferencias de cuantización mayores de lo normal. Con load_in_4bit=False Unsloth
    # selecciona 16-bit LoRA automáticamente (notebook oficial Qwen3.5 0.8B Vision).
    # QLORA=1 fuerza 4-bit; si 16-bit no está disponible, se cae a 4-bit.
    usar_qlora = env("QLORA", "0") == "1"
    cargado_16 = False
    if not usar_qlora:
        for extra in ({"load_in_4bit": False, "load_in_16bit": True}, {"load_in_4bit": False}):
            try:
                model, tokenizer = FastLanguageModel.from_pretrained(
                    model_name=args.modelo_base,
                    max_seq_length=args.max_len,
                    dtype=None,
                    **extra,
                )
                cargado_16 = True
                print(f"[2/3] Base cargada en 16-bit (LoRA recomendado para Qwen3.5) con {extra}.", flush=True)
                break
            except Exception as exc:
                print(f"[2/3] Aviso: intento 16-bit {extra} falló ({exc}).", flush=True)
    if not cargado_16:
        print("[2/3] Cargando en QLoRA 4-bit (fallback).", flush=True)
        model, tokenizer = FastLanguageModel.from_pretrained(
            model_name=args.modelo_base,
            max_seq_length=args.max_len,
            dtype=None,
            load_in_4bit=True,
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
    escribir_jsonl(DATA / "train_mix.jsonl", [{"text": t} for t in textos])
    dataset = Dataset.from_list([{"text": t} for t in textos])

    objetivos = [t.strip() for t in env("LORA_TARGETS", "q_proj,k_proj,v_proj,o_proj,gate_proj,up_proj,down_proj").split(",") if t.strip()]
    comunes = dict(
        r=int(env("LORA_R", "16")),
        lora_alpha=int(env("LORA_ALPHA", "16")),
        lora_dropout=0.0,
        use_gradient_checkpointing="unsloth",
        random_state=args.seed,
    )
    try:
        model = FastLanguageModel.get_peft_model(model, target_modules=objetivos, **comunes)
    except Exception as exc:
        print(f"[2/3] target_modules={objetivos} no válidos ({exc}); usando 'all-linear'.", flush=True)
        model = FastLanguageModel.get_peft_model(model, target_modules="all-linear", **comunes)

    soporta_bf16 = bool(torch.cuda.is_available() and torch.cuda.is_bf16_supported())
    opciones = dict(
        dataset_text_field="text",
        # T4 (Turing) no soporta bf16; en Ampere+ se usa bf16.
        bf16=soporta_bf16,
        fp16=bool(torch.cuda.is_available() and not soporta_bf16),
        tf32=soporta_bf16,
        per_device_train_batch_size=int(env("BATCH_SIZE", "2")),
        gradient_accumulation_steps=int(env("GRAD_ACC", "8")),
        warmup_steps=int(env("WARMUP_STEPS", "5")),
        num_train_epochs=float(env("EPOCAS", "1")),
        learning_rate=float(env("LEARNING_RATE", "2e-4")),
        logging_steps=int(env("LOGGING_STEPS", "5")),
        optim="adamw_8bit" if torch.cuda.is_available() else "adamw_torch",
        weight_decay=0.01,
        lr_scheduler_type="linear",
        seed=args.seed,
        output_dir=str(out_dir / "checkpoints"),
        report_to="none",
        save_strategy="no",
        packing=False,
    )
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

    print(f"[2/3] Entrenando {len(textos)} trayectorias ({n_nuevas} nuevas + {n_base} base) 1 época…", flush=True)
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
    nombre_gguf = env("NOMBRE_GGUF", "Kitsune-1.0-0.8B-Q4_K_M.gguf")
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
        "epochs": float(env("EPOCAS", "1")),
        "n_nuevas": n_nuevas,
        "n_base": n_base,
        "n_total": len(mezcla),
        "max_think_chars": args.max_think_chars,
        "seed": args.seed,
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
        max_len=int(env("MAX_LEN", "4096")),
        max_think_chars=int(env("MAX_THINK_CHARS", "1200")),
        seed=int(env("SEED", "3407")),
        sin_gpu=args_cli.sin_gpu,
    )
    proporcion_base = float(env("PROPORCION_BASE", "0.30"))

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
    mezcla, n_base = mezclar(nuevas, base, proporcion_base, args.seed)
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
        f"({n_base / len(mezcla):.0%} base)"
    )
    if args.sin_gpu:
        out_dir.mkdir(parents=True, exist_ok=True)
        escribir_jsonl(out_dir / "mezcla_preview.jsonl", [{"messages": tr["messages"]} for tr in mezcla[:50]])
        guardar_json(
            DATA / "entrenamiento.json",
            {"entrenado": False, "fecha": ahora_utc(), "motivo": "modo --sin-gpu (validación de mezcla)", "n_nuevas": len(nuevas), "n_base": n_base, "n_total": len(mezcla)},
        )
        publicar_github_output(entrenado="0")
        return

    out_dir.mkdir(parents=True, exist_ok=True)
    meta = entrenar(args, mezcla, out_dir, len(nuevas), n_base)
    guardar_json(
        DATA / "entrenamiento.json",
        {"entrenado": True, "fecha": ahora_utc(), "n_nuevas": len(nuevas), "n_base": n_base, "n_total": len(mezcla), "gguf": meta},
    )
    publicar_github_output(entrenado="1")
    print(f"[2/3] Entrenamiento y exportación GGUF listos: {meta['archivo_gguf']} ({meta['metodo_cuantizacion']}, sha256={meta['sha256'][:12]}…)")


if __name__ == "__main__":
    try:
        main()
    except KeyboardInterrupt:
        sys.exit(130)
