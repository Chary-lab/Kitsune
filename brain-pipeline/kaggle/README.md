# Kernels de Kaggle · Kitsune Power Data Flywheel

Este directorio contiene el runner de Kaggle y la metadata del kernel semanal. El repo público
**no** guarda cuentas, tokens ni secretos: el workflow de GitHub los inyecta en una copia privada
 temporal del kernel en el momento de lanzarlo.

## Kernels

| Kernel | Tipo | Uso |
|---|---|---|
| `recargarcod/kitsune-1-0-flywheel-recargarcod` | Notebook privado | **Beta manual** del 25/12/2026 con el seed de 10k (7.000 nuevas + 3.000 base). Versión 3 cometida en Kaggle; terminó en `COMPLETE` y publicó `1.1.0`. |
| `recargarcod/kitsune-flywheel-weekly` | Script kernel privado | Kernel semanal generado por `.github/workflows/autotrain.yml` (`variable KAGGLE_KERNEL`). El workflow lo actualiza y lo lanza; no se ejecuta desde el repo público directamente. |

## Flujo autónomo semanal (GitHub Actions → Kaggle → HF)

`.github/workflows/autotrain.yml` (domingos 03:00 UTC o `workflow_dispatch`):

1. Genera una carpeta temporal con `kaggle_train.py` y `kernel-metadata.json` reales usando:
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
     comunidad = nuevas aceptadas + historial `curated/**` muestreado, más 30 % de base curada;
     después archiva las nuevas aceptadas en `curated/AAAA-MM-DD_<ts>.jsonl` para que el modelo
     evolucione sin olvidar lo aprendido. `curated/seed_10k.jsonl` es el historial del `1.1.0`;
   - entrena 1 época desde `unsloth/Qwen3.5-0.8B` (LoRA 16-bit recomendado; fallback 4-bit),
     evalúa antes/después sobre las 112 tareas de `eval_set.jsonl`, exporta GGUF `q4_k_m`
     (`Kitsune-1.0-0.8B-Q4_K_M.gguf` + `mmproj`), calcula SemVer y publica en HF;
   - actualiza `state/version.json`, `state/ultima_publicacion.json` y
     `reports/eval_reporte_latest.json` del dataset privado.

## Modo seed beta (solo manual)

El seed de 10k se usa únicamente con `KITSUNE_SEED_MODE=1` (la beta se lanzó con un runner que
lo activaba al detectar `seed_10k.jsonl` + `base_curada_3k.jsonl`). El runner público actual
tiene el modo seed desactivado por defecto para que las corridas semanales procesen el inbox de
la comunidad y no vuelvan a entrenar el seed.

Archivos del dataset privado usados por la beta:

- `seed_10k.jsonl` (7.000 trayectorias nuevas), `base_curada_3k.jsonl` (3.000 base),
  `eval_set.jsonl` (100 código + 12 generales), `seed_manifest.json`.
- El script que los genera es `brain-pipeline/scripts/generar_seed_10k.py`.

## Ejecución manual de una corrida semanal

```powershell
# Desde la raíz del repo (requiere kaggle CLI autenticado con KAGGLE_API_TOKEN)
$env:KAGGLE_KERNEL = "recargarcod/kitsune-flywheel-weekly"
$env:HF_DATASET_REPO = "recargarcod1/kitsune-flywheel"
$env:HF_MODEL_REPO = "recargarcod1/Kitsune-1.0-0.8B-GGUF"
$env:HF_TOKEN = "<token>"
python -m kaggle kernels push -p <carpeta-generada> --accelerator NvidiaTeslaT4
```

No uses `kaggle kernels push -p brain-pipeline/kaggle` directamente: el `id` y los repos de ese
directorio son marcadores `TU_USUARIO` a propósito; el workflow los sustituye en la copia
temporal privada.

## Notas técnicas

- La cuenta de Kaggle debe tener teléfono verificado y cierta antigüedad para ejecutar kernels;
  la beta ya se ejecutó correctamente en T4 x2.
- Los outputs del job se consultan con `python -m kaggle kernels status <kernel>` y
  `python -m kaggle kernels output <kernel> -p <dir>`.
- El `HF_TOKEN` debe tener permiso de escritura sobre el dataset privado y el repo de modelo.
- El dataset privado y el repo del modelo son los definidos en `brain-pipeline/README.md`.
