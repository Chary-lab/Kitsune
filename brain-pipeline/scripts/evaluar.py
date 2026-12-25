"""Evaluación antes/después del fine-tune de Kitsune 1.0 0.8B.

Mide sobre un conjunto fijo y reservado (`eval_set.jsonl`):
  - tasa de llamadas a herramienta con JSON válido y herramienta del catálogo,
  - acierto de la primera herramienta y de los argumentos esperados,
  - intención de verificar (exec_shell / blood_verify / blood_run),
  - disciplina de pensamiento (bloque conciso, presupuesto <= 300 tokens aprox.),
  - no regresión en preguntas generales (respuesta esperada).

Se usa desde `2_entrenar.py` cuando existe `EVAL_PATH`: evalúa la base antes del
entrenamiento y el modelo ajustado después, y guarda `out/eval_reporte.json`.
La generación es greedy y por lotes (`EVAL_BATCH`, por defecto 8) para tardar
minutos, no horas, en una T4.
"""
from __future__ import annotations

import json
import re
import time
from pathlib import Path

TOOL_CALL_RE = re.compile(r"<tool_call>\s*(\{.*?\})\s*</tool_call>", re.S)
THINK_RE = re.compile(r"<(?:think|thinking)>(.*?)</(?:think|thinking)>", re.S)
OPEN_THINK = "<think>"
CLOSE_THINK = "</think>"

TOOLS_VALIDAS = {
    "blood_map",
    "blood_grep",
    "blood_find",
    "blood_json",
    "read_file",
    "edit_file",
    "write_file",
    "create_project",
    "exec_shell",
    "spawn_subagent",
    "question",
    "web_search",
    "web_fetch",
    "blood_verify",
    "blood_run",
    "skill",
    "memory",
    "propose_learning",
    "list_dir",
}
TOOLS_VERIFICACION = {"exec_shell", "blood_verify", "blood_run"}
MAX_THINK_CHARS = 1200  # ~300 tokens


def cargar_eval(path: str | Path) -> list[dict]:
    filas = []
    with open(path, "r", encoding="utf-8") as fh:
        for linea in fh:
            linea = linea.strip()
            if not linea:
                continue
            try:
                obj = json.loads(linea)
            except json.JSONDecodeError:
                continue
            if isinstance(obj, dict) and isinstance(obj.get("messages"), list):
                filas.append(obj)
    return filas


def _tokenizador_texto(tokenizer):
    """Qwen3.5 devuelve un procesador multimodal (imágenes primero); para texto puro
    se usa el tokenizador interno. Si ya es un tokenizador normal, se devuelve tal cual."""
    for attr in ("tokenizer", "text_tokenizer"):
        interno = getattr(tokenizer, attr, None)
        if interno is not None and hasattr(interno, "batch_decode"):
            return interno
    return tokenizer


def construir_prompt(tokenizer, messages: list[dict]) -> str:
    """Aplica la plantilla de chat con el pensamiento activado (Qwen3.5 lo trae off)."""
    try:
        return tokenizer.apply_chat_template(
            messages,
            tokenize=False,
            add_generation_prompt=True,
            enable_thinking=True,
        )
    except TypeError:
        return tokenizer.apply_chat_template(messages, tokenize=False, add_generation_prompt=True)


def _think_chars(texto: str) -> tuple[bool, int]:
    bloques = THINK_RE.findall(texto)
    if bloques:
        return True, sum(len(b) for b in bloques)
    # Qwen3.5: la plantilla con enable_thinking=True ya deja abierto OPEN_THINK en el prompt,
    # así que la salida generada solo trae el razonamiento + la etiqueta de cierre.
    if CLOSE_THINK in texto and OPEN_THINK not in texto:
        antes = texto.split(CLOSE_THINK, 1)[0]
        return True, len(antes.strip())
    for apertura in (OPEN_THINK, "<thinking>"):
        if apertura in texto:
            # Bloque abierto sin cerrar: cuenta lo que hay tras la apertura.
            return True, len(texto.split(apertura, 1)[1])
    return False, 0


def analizar_salida(texto: str, expected: dict | None) -> dict:
    expected = expected or {}
    raw_calls = TOOL_CALL_RE.findall(texto)
    parsed: list[dict] = []
    invalidas = 0
    for raw in raw_calls:
        try:
            obj = json.loads(raw)
        except json.JSONDecodeError:
            invalidas += 1
            continue
        if (
            isinstance(obj, dict)
            and isinstance(obj.get("name"), str)
            and isinstance(obj.get("arguments"), dict)
        ):
            parsed.append(obj)
        else:
            invalidas += 1
    nombres = [c["name"] for c in parsed]
    args_texto = " ".join(json.dumps(c["arguments"], ensure_ascii=False) for c in parsed)
    tiene_think, think_chars = _think_chars(texto)
    tools_validas = all(n in TOOLS_VALIDAS for n in nombres)
    json_ok = bool(raw_calls) and invalidas == 0 and tools_validas
    esperada = expected.get("herramienta")
    contiene = [str(k).lower() for k in expected.get("args_contienen", []) if str(k).strip()]
    primer_tool = nombres[0] if nombres else None
    r = {
        "tiene_think": tiene_think,
        "think_chars": think_chars,
        "think_ok": tiene_think and 0 < think_chars <= MAX_THINK_CHARS,
        "n_tool_calls": len(parsed),
        "tools": nombres[:6],
        "json_ok": json_ok,
        "primer_tool_ok": (primer_tool == esperada) if esperada else bool(parsed),
        "args_ok": (all(k in args_texto.lower() for k in contiene) if contiene else bool(parsed)),
        "verifica": any(n in TOOLS_VERIFICACION for n in nombres),
    }
    if expected.get("tipo") == "general":
        claves = [str(k).lower() for k in expected.get("respuesta_contiene", [])]
        # La respuesta va después del último </think> (si lo hay); no debe llamar herramientas.
        cuerpo = texto.rsplit(CLOSE_THINK, 1)[-1] if CLOSE_THINK in texto else texto
        cuerpo = cuerpo.strip()
        r["sin_tools"] = not raw_calls
        r["general_ok"] = (
            bool(cuerpo)
            and not raw_calls
            and (all(k in cuerpo.lower() for k in claves) if claves else True)
        )
    return r


def resumir(resultados: list[dict], expected_rows: list[dict]) -> dict:
    coding = [
        (res, row.get("expected") or {})
        for res, row in zip(resultados, expected_rows)
        if (row.get("expected") or {}).get("tipo", "coding") == "coding"
    ]
    general = [
        (res, row.get("expected") or {})
        for res, row in zip(resultados, expected_rows)
        if (row.get("expected") or {}).get("tipo") == "general"
    ]
    n = len(coding)

    con_llamada = [(res, exp) for res, exp in coding if res.get("n_tool_calls", 0) > 0]
    tool_rate = len(con_llamada) / n if n else 0.0
    json_rate = (
        sum(1.0 for res, _ in con_llamada if res.get("json_ok")) / max(1, len(con_llamada))
        if con_llamada
        else 0.0
    )
    primer_rate = sum(1.0 for res, _ in coding if res.get("primer_tool_ok")) / n if n else 0.0
    args_rate = sum(1.0 for res, _ in coding if res.get("args_ok")) / n if n else 0.0
    verifica_rate = sum(1.0 for res, _ in coding if res.get("verifica")) / n if n else 0.0
    think_ok_rate = sum(1.0 for res, _ in coding if res.get("think_ok")) / n if n else 0.0
    think_present_rate = sum(1.0 for res, _ in coding if res.get("tiene_think")) / n if n else 0.0
    think_chars = [
        res["think_chars"]
        for res, _ in coding
        if res.get("tiene_think") and res.get("think_chars", 0) > 0
    ]
    avg_think = sum(think_chars) / len(think_chars) if think_chars else 0.0
    general_ok = (
        sum(1.0 for res, _ in general if res.get("general_ok")) / len(general) if general else 0.0
    )
    general_sin_tools = (
        sum(1.0 for res, _ in general if res.get("sin_tools")) / len(general) if general else 0.0
    )
    coding_score = (
        0.20 * tool_rate
        + 0.15 * json_rate
        + 0.20 * primer_rate
        + 0.15 * args_rate
        + 0.15 * verifica_rate
        + 0.15 * think_ok_rate
    )
    # 75% herramientas + 25% general: una regresión conversacional pesa lo suficiente.
    global_score = 0.75 * coding_score + 0.25 * general_ok if general else coding_score
    return {
        "n_coding": n,
        "n_general": len(general),
        "tool_call_rate": round(tool_rate, 4),
        "json_valido_rate": round(json_rate, 4),
        "primer_tool_ok_rate": round(primer_rate, 4),
        "args_ok_rate": round(args_rate, 4),
        "verificacion_rate": round(verifica_rate, 4),
        "think_present_rate": round(think_present_rate, 4),
        "think_ok_rate": round(think_ok_rate, 4),
        "avg_think_chars": round(avg_think, 1),
        "general_ok_rate": round(general_ok, 4),
        "general_sin_tools_rate": round(general_sin_tools, 4),
        "coding_score": round(coding_score, 4),
        "score_global": round(global_score, 4),
    }


def evaluar_modelo(
    model,
    tokenizer,
    eval_path: str | Path,
    max_new_tokens: int = 256,
    limite: int | None = None,
    etiqueta: str = "eval",
    batch_size: int = 8,
) -> dict:
    import torch

    filas = cargar_eval(eval_path)
    if limite and limite > 0:
        filas = filas[:limite]
    resultados: list[dict] = []
    detalles: list[dict] = []
    t0 = time.time()
    fue_entrenando = bool(getattr(model, "training", False))
    model.eval()
    tok = _tokenizador_texto(tokenizer)
    if tok.pad_token_id is None:
        tok.pad_token = tok.eos_token
    pad_id = tok.pad_token_id if tok.pad_token_id is not None else tok.eos_token_id
    pad_anterior = getattr(tok, "padding_side", "right")
    tok.padding_side = "left"
    device = next(model.parameters()).device
    tam = max(1, int(batch_size))
    try:
        for inicio in range(0, len(filas), tam):
            lote = filas[inicio : inicio + tam]
            prompts = [construir_prompt(tokenizer, fila["messages"]) for fila in lote]
            try:
                entradas = tok(prompts, return_tensors="pt", padding=True)
            except Exception:
                entradas = tokenizer(text=prompts, return_tensors="pt", padding=True)
            entradas = {k: v.to(device) for k, v in entradas.items() if hasattr(v, "to")}
            with torch.no_grad():
                salida = model.generate(
                    **entradas,
                    max_new_tokens=max_new_tokens,
                    do_sample=False,
                    pad_token_id=pad_id,
                    eos_token_id=tok.eos_token_id,
                )
            nuevo = salida[:, entradas["input_ids"].shape[1] :]
            textos = tok.batch_decode(nuevo, skip_special_tokens=True)
            for fila, texto in zip(lote, textos):
                res = analizar_salida(texto, fila.get("expected"))
                res["id"] = fila.get("id", f"eval-{inicio}")
                res["familia"] = fila.get("familia", "")
                resultados.append(res)
                detalles.append(
                    {
                        "id": res["id"],
                        "familia": res["familia"],
                        "tools": res["tools"],
                        "json_ok": res["json_ok"],
                        "primer_tool_ok": res["primer_tool_ok"],
                        "verifica": res["verifica"],
                        "think_chars": res["think_chars"],
                        "programa_chars": len(texto),
                    }
                )
            hecho = min(inicio + tam, len(filas))
            print(f"[{etiqueta}] {hecho}/{len(filas)} evaluados ({time.time() - t0:.0f}s)", flush=True)
    finally:
        tok.padding_side = pad_anterior
        if fue_entrenando:
            model.train()
    resumen = resumir(resultados, filas)
    resumen["segundos"] = round(time.time() - t0, 1)
    resumen["batch_size"] = tam
    resumen["detalles"] = detalles
    return resumen


def comparar(antes: dict, despues: dict) -> dict:
    claves = [
        "tool_call_rate",
        "json_valido_rate",
        "primer_tool_ok_rate",
        "args_ok_rate",
        "verificacion_rate",
        "think_ok_rate",
        "avg_think_chars",
        "general_ok_rate",
        "general_sin_tools_rate",
        "score_global",
    ]
    deltas = {k: round(float(despues.get(k, 0)) - float(antes.get(k, 0)), 4) for k in claves}
    return {"antes": {k: antes.get(k) for k in claves}, "despues": {k: despues.get(k) for k in claves}, "delta": deltas}


def imprimir_comparativa(reporte: dict) -> None:
    antes, despues, delta = reporte["antes"], reporte["despues"], reporte["delta"]
    print("\n=== Evaluación antes/después (Kitsune 1.0 0.8B) ===", flush=True)
    print(f"{'métrica':<22}{'antes':>10}{'después':>10}{'delta':>10}", flush=True)
    for k in [
        "tool_call_rate",
        "json_valido_rate",
        "primer_tool_ok_rate",
        "args_ok_rate",
        "verificacion_rate",
        "think_ok_rate",
        "general_ok_rate",
        "general_sin_tools_rate",
        "score_global",
    ]:
        print(
            f"{k:<22}{float(antes.get(k, 0)) * 100:>9.1f}%{float(despues.get(k, 0)) * 100:>9.1f}%"
            f"{(float(delta.get(k, 0)) * 100):>+9.1f}%",
            flush=True,
        )
    print(
        f"{'avg_think_chars':<22}{float(antes.get('avg_think_chars', 0)):>10.1f}"
        f"{float(despues.get('avg_think_chars', 0)):>10.1f}{float(delta.get('avg_think_chars', 0)):>+10.1f}",
        flush=True,
    )
    print("==============================================\n", flush=True)
