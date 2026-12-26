# Kernels de Kaggle · Kitsune Power Data Flywheel

Este directorio contiene el runner de Kaggle y la metadata del kernel semanal. El repo público
**no** guarda cuentas, tokens ni secretos: el workflow de GitHub los inyecta en una copia privada
 temporal del kernel en el momento de lanzarlo.

> **Guía de entrenamiento obligatoria:** [`docs/ENTRENAMIENTO-UNSLOTH-QWEN3.5.md`](../../docs/ENTRENAMIENTO-UNSLOTH-QWEN3.5.md)
> — `transformers` v5, LoRA 16-bit, una GPU T4, packing automático, máscara de respuestas y GGUF.

## Kernels

| Kernel | Tipo | Uso |
|---|---|---|
| `recargarcod/kitsune-1-0-flywheel-recargarcod` | Notebook privado | **Reentrenamiento manual 15k** (25-26/12/2026, `KITSUNE_SEED_MODE=1`, 10.500 nuevas + 4.500 base, ~30% general). Publicó el `1.1.0` corregido: `score_global` 0.2301 → 0.8614 (+63,1 pts), tool calls/JSON 100%, `general_sin_tools_rate` 100%. El `1.1.0` tool-only anterior (10k) fue retirado. |
| `recargarcod/kitsune-flywheel-weekly` | Kernel **notebook** privado | Kernel semanal generado por `.github/workflows/autotrain.yml` (`variable KAGGLE_KERNEL`). El workflow lo actualiza y lo lanza; no se ejecuta desde el repo público directamente. (El tipo `script` fallaba en Kaggle en la fase `nbconvert`; por eso se genera un `.ipynb` de una celda.) |

## Flujo autónomo semanal (GitHub Actions → Kaggle → HF)

`.github/workflows/autotrain.yml` (domingos 03:00 UTC o `workflow_dispatch`):

1. Genera una carpeta temporal con `kaggle_train.ipynb` (notebook de una celda con
   `kaggle_train.py` inyectado) y `kernel-metadata.json` reales usando:
   - variables de repositorio: `KAGGLE_KERNEL`, `HF_DATASET_REPO`, `HF_MODEL_REPO`;
   - secretos: `KAGGLE_API_TOKEN`, `HF_TOKEN`.
2. Inyecta `HF_TOKEN` solo en el código del kernel **privado** que sube a Kaggle (nunca en el
   repo público ni en los logs) y ejecuta `kaggle kernels push --accelerator NvidiaTeslaT4`.
3. Espera el estado del kernel (`COMPLETE`/`ERROR`) y descarga el log si falla.
4. El runner de Kaggle:
   - descarga `pipeline/scripts/`, `eval_set.jsonl`, `state/**`, `base_curada_3k.jsonl` y el
     inbox del dataset privado;
   - deduplica SHA-256 + similitud semántica >85 % (`1_deduplicar.py`);
   - **umbral**: solo entrena si hay ≥ `MIN_NUEVAS` (1000 por defecto) trayectorias nuevas
     únicas. Si hay menos, **conserva el inbox** para acumular y termina sin entrenar;
     `FORZAR_ENTRENAMIENTO=1` (input `forzar` en `workflow_dispatch`) permite una mejora
     crítica con menos datos;
   - **replay acumulativo**: cada entrenamiento usa hasta `MAX_COMUNIDAD` (7000) ejemplos de
     comunidad = nuevas aceptadas + historial `curated/**` muestreado, más base curada
     (`base_curada_4500.jsonl` > `base_curada_3k.jsonl` > `base_curada.jsonl`) y un colchón
     mínimo del **25% de ejemplos generales** (`PROPORCION_GENERAL_MIN=0.25`); después archiva
     las nuevas aceptadas en `curated/AAAA-MM-DD_<ts>.jsonl` para que el modelo evolucione sin
     olvidar lo aprendido;
   - instala `unsloth`/`unsloth_zoo`, `trl==0.22.2`, `transformers>=5.2,<6` (Qwen3.5 exige v5),
     `tokenizers` 0.22–0.23, `torchao>=0.16.0`, `torchvision`/`pillow` y ejecuta
     `unsloth install-kernels`; fija `CUDA_VISIBLE_DEVICES=0` para entrenar en una sola T4
     (`KITSUNE_ALL_GPUS=1` deja todas visibles);
   - entrena 1 época desde `unsloth/Qwen3.5-0.8B` con LoRA 16-bit (recomendado por Unsloth para
     Qwen3.5; sin fallback silencioso a 4-bit), `r=16/alpha=16`, batch efectivo 16 (2×8),
     `lr=2e-4`, `MAX_LEN=2048` (override por entorno), packing automático, warmup ~5%, máscara de
     respuestas verificada y exporta GGUF `q4_k_m`
     (`Kitsune-0.8B-Q4_K_M.gguf` + `mmproj`), calcula SemVer y publica en HF;
   - evalúa antes/después sobre las **136 tareas** de `eval_set.jsonl` (100 de código + 36
     generales; las generales exigen responder sin tool calls);
   - actualiza `state/version.json`, `state/ultima_publicacion.json` y
     `reports/eval_reporte_latest.json` del dataset privado.

## Modo seed beta (solo manual)

El seed de 10k se usa únicamente con `KITSUNE_SEED_MODE=1` (la beta se lanzó con un runner que
lo activaba al detectar `seed_10k.jsonl` + `base_curada_3k.jsonl`). El runner público actual
tiene el modo seed desactivado por defecto para que las corridas semanales procesen el inbox de
la comunidad y no vuelvan a entrenar el seed.

Archivos del dataset privado para el entrenamiento manual:

- **15k (recomendado)**: `seed_15k.jsonl` (10.500 nuevas, ~27% general) +
  `base_curada_4500.jsonl` (4.500 base, ~36% general) = 15.000 filas (~30% general) y
  `eval_set.jsonl` (100 código + 36 generales). Se generan con
  `python brain-pipeline/scripts/generar_seed_10k.py --nuevas 10500 --base 4500`.
- **10k (compatibilidad semanal)**: `seed_10k.jsonl` + `base_curada_3k.jsonl`.
- El kernel elige automáticamente el par 15k si existe (`KITSUNE_SEED_FILE` /
  `KITSUNE_BASE_SEED_FILE` permiten forzar otro par); el modo seed solo se activa con
  `KITSUNE_SEED_MODE=1`.
- El script que los genera es `brain-pipeline/scripts/generar_seed_10k.py`; incluye la familia
  `general_chat` (sin herramientas) y excluye `invalid_json` del entrenamiento.
- Antes del primer entrenamiento desde la base se reemplaza `curated/seed_10k.jsonl` por el nuevo
  seed y se resetea `state/version.json` a `{"version": "1.0.0"}` para que el primer modelo
  corregido se publique como `1.1.0`.

## Ejecución manual de una corrida semanal

```powershell
# Desde la raíz del repo (requiere kaggle CLI autenticado con KAGGLE_API_TOKEN)
$env:KAGGLE_KERNEL = "recargarcod/kitsune-flywheel-weekly"
$env:HF_DATASET_REPO = "recargarcod1/kitsune-flywheel"
$env:HF_MODEL_REPO = "recargarcod1/Kitsune-0.8B-GGUF"
$env:HF_TOKEN = "<token>"
python -m kaggle kernels push -p <carpeta-generada> --accelerator NvidiaTeslaT4
```

No uses `kaggle kernels push -p brain-pipeline/kaggle` directamente: el `id` y los repos de ese
directorio son marcadores `TU_USUARIO` a propósito; el workflow los sustituye en la copia
temporal privada.

## Notas técnicas

- Antes de cambiar hiperparámetros o dependencias de entrenamiento, consulta
  `docs/ENTRENAMIENTO-UNSLOTH-QWEN3.5.md` (consejos oficiales de Unsloth para Qwen3.5-0.8B).
- **Modelo por defecto**: el kernel siempre entrena desde la base limpia
  `unsloth/Qwen3.5-0.8B`. Tras el reentrenamiento 15k corregido (`1.1.0`), los clientes usan
  por defecto `recargarcod1/Kitsune-0.8B-GGUF` y se auto-actualizan; la base limpia
  `unsloth/Qwen3.5-0.8B-GGUF` queda como fallback o si se define `KITSUNE_MODEL_REPO`.
- **Los kernels de tipo `script` fallan en Kaggle** (`nbconvert` intenta leer el `.py` como
  notebook): el workflow y el lanzamiento manual generan un `.ipynb` de una celda
  (`kernel_type: notebook`, `code_file: kaggle_train.ipynb`).
- La cuenta de Kaggle debe tener teléfono verificado y cierta antigüedad para ejecutar kernels;
  la beta ya se ejecutó correctamente en T4 x2. El kernel de 15k se lanza con el mismo
  `kaggle kernels push -p <carpeta-generada> --accelerator NvidiaTeslaT4` inyectando
  `KITSUNE_SEED_MODE=1` y el `HF_TOKEN` en la copia privada.
- Los outputs del job se consultan con `python -m kaggle kernels status <kernel>` y
  `python -m kaggle kernels output <kernel> -p <dir>`.
- El `HF_TOKEN` debe tener permiso de escritura sobre el dataset privado y el repo de modelo.
- El dataset privado y el repo del modelo son los definidos en `brain-pipeline/README.md`.
