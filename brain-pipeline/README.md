# Kitsune Power · Data Flywheel (`brain-pipeline/`)

Ciclo autónomo de mejora semanal para **Kitsune 0.8B**, el modelo local gratuito que
sirve el host embebido **Kitsune Power** (`llama.cpp` embebido + GGUF) dentro del binario de Kitsune.

> **Guía obligatoria de entrenamiento:** [`docs/ENTRENAMIENTO-UNSLOTH-QWEN3.5.md`](../docs/ENTRENAMIENTO-UNSLOTH-QWEN3.5.md)
> — versiones (`transformers` v5), LoRA 16-bit, packing, máscara de respuestas, longitudes y GGUF.

```text
Kitsune (desktop)                         Nube gratuita                              Usuarios
─────────────────                         ─────────────                              ───────
turno verificado (exit_code 0)
   │  evaluator.rs (sin clics)
   │  sanitizer.rs (rutas/claves → /workspace, <REDACTED>)
   │  uploader.rs (tokio::spawn, 12 s de gracia)
   ▼
POST NDJSON ──► Cloudflare Worker ──► dataset privado HF (`inbox/…`)
                                            │
                     cada domingo 03:00 UTC ▼  .github/workflows/autotrain.yml
                     1_deduplicar.py  → SHA-256 + similitud semántica > 85% (all-MiniLM-L6-v2)
                     2_entrenar.py    → 70% nuevas únicas + 30% base_curada, Unsloth 1 época
                                        desde `unsloth/Qwen3.5-0.8B` → GGUF `q4_k_m` (compatible con el motor local `llama.cpp`)
                     3_publicar.py    → sube `Kitsune-0.8B-Q4_K_M.gguf` a HF,
                                        actualiza estado y limpia el inbox
                                            │
                                            ▼
                     repo HF del modelo (`KITSUNE_MODEL_REPO`) ──► los clientes detectan la
                     nueva revisión de `main` y descargan el GGUF automáticamente
```

## 1. Qué aporta cada pieza del cliente

| Archivo (en `crates/kitsune-desktop/src/`) | Función |
|---|---|
| `ai/local_engine.rs` | Motor local nativo `llama.cpp` embebido (`llama-cpp-2`, sin ejecutables externos): **instalación silenciosa en segundo plano** al elegir Kitsune Power (`warm_up`: descarga ~533 MB con porcentaje/ETA visible en la barra superior y en Ajustes → Preferencias, y carga en memoria), caché en `<state_dir>/models/`, apagado y liberación de RAM/VRAM al cambiar a un modelo de API, detección silenciosa de GPU NVIDIA/Metal (features `gpu-cuda` / `gpu-metal` / `gpu-vulkan`; por defecto CPU multihilo), GGUF `Q4_K_M`, prompt ChatML con pensamiento activado, streaming con herramientas y freno anti-bucle de 300 tokens. |
| `flywheel/evaluator.rs` | Aprueba una trayectoria solo si: turno `Completed`, sin bucle, sin JSON inválido sin corregir, verificado con la última verificación después de la última edición en `exit_code 0`, con fricción real y sin pasos triviales/repetitivos. |
| `flywheel/sanitizer.rs` | Regex de privacidad: rutas `C:\Users\…`, `/home/…`, `/Users/…`, UNC → `/workspace/…`; `sk-…`, `hf_…`, `ghp_…`, Bearer, variables `*_TOKEN`, `*_API_KEY`, JSON `"api_key"`, PEM → `<REDACTED>`. |
| `flywheel/uploader.rs` | Cola global + `tokio::spawn`; espera 12 s antes de enviar (si el usuario revierte un archivo desde el Inspector se cancela todo lo pendiente), sanitiza antes de encolar y hace `POST` NDJSON al Worker. |

El cliente solo envía si el usuario mantiene activo **Ajustes → Preferencias → Envío anónimo de mejoras**
(activado por defecto en Modo Gratuito Comunitario) y existe `KITSUNE_FLYWHEEL_ENDPOINT`.

## 2. Configuración (sustituye los marcadores)

| Dato | Marcador | Dónde va |
|---|---|---|
| Usuario u organización de Hugging Face | `TU_USUARIO` | nombres de repo de abajo |
| Dataset privado de aportes | `TU_USUARIO/kitsune-flywheel` | Worker `HF_DATASET_REPO`, `HF_DATASET_REPO` en Kaggle/scripts |
| Repo público del GGUF | `TU_USUARIO/Kitsune-0.8B-GGUF` | `HF_MODEL_REPO` y clientes `KITSUNE_MODEL_REPO` |
| URL del Worker | `https://kitsune-flywheel.TU_SUBDOMINIO.workers.dev/` | clientes `KITSUNE_FLYWHEEL_ENDPOINT` |
| Token compartido Worker↔clientes | aleatorio largo | secreto `FLYWHEEL_TOKEN` del Worker y `KITSUNE_FLYWHEEL_TOKEN` en clientes |
| Usuario de Kaggle | `TU_USUARIO` | `brain-pipeline/kaggle/kernel-metadata.json` y variable de repo `KAGGLE_KERNEL` |

Los tokens nunca se guardan en el repositorio: van en secretos (Cloudflare, Kaggle, GitHub)
o en variables de entorno de tu máquina. El cliente no envía nada mientras
`KITSUNE_FLYWHEEL_ENDPOINT` no esté definido.

## 3. Desplegar el Worker (Cloudflare, plan gratuito)

```powershell
cd brain-pipeline/worker
npx wrangler login
# Edita wrangler.toml → HF_DATASET_REPO = "TU_USUARIO/kitsune-flywheel"
npx wrangler secret put HF_TOKEN          # token HF con escritura sobre el dataset y el repo del modelo
npx wrangler secret put FLYWHEEL_TOKEN    # token aleatorio compartido que usarán los clientes
npx wrangler deploy                        # publica https://kitsune-flywheel.TU_SUBDOMINIO.workers.dev/
```

- Acepta `POST /` con cuerpo NDJSON (`una trayectoria {"messages":[…]} por línea`, máx. 2 MB).
- Valida esquema y roles (`system`, `user`, `assistant`, `tool`), descarta líneas inválidas.
- Guarda cada lote como `inbox/AAAA-MM-DD/<uuid>.jsonl` en el dataset privado mediante la API
  de commits NDJSON de Hugging Face (`HF_TOKEN` como secreto, nunca en el código).
- `index.js` ocupa menos de 60 líneas. Prueba rápida: `POST` sin token → `401`, cuerpo inválido
  → `422`, trayectoria válida → `200 {"ok":true,"accepted":N,...}`.

## 4. Kaggle (GPU) y GitHub Actions

1. Crea el **dataset privado** `TU_USUARIO/kitsune-flywheel` y el **repo de modelo público**
   `TU_USUARIO/Kitsune-0.8B-GGUF` en Hugging Face. Sube `data/base_curada.jsonl`,
   `seed_*.jsonl`, `base_curada_*.jsonl`, `eval_set.jsonl`, `seed_manifest.json` y
   `pipeline/scripts/*.py` al dataset privado.
2. Notebook/kernel de Kaggle: usa `brain-pipeline/kaggle/kaggle_train.py` y
   `brain-pipeline/kaggle/kernel-metadata.json` (`enable_gpu`, `enable_internet`, `is_private`).
   El script instala Unsloth/TRL/PEFT/accelerate, descarga `base_curada*.jsonl`, `eval_set.jsonl`,
   `state/**`, `curated/**` y `pipeline/scripts/` del dataset privado. En modo seed
   (`KITSUNE_SEED_MODE=1`) prefiere el **seed 15k** (`seed_15k.jsonl` + `base_curada_4500.jsonl`)
   y cae al 10k (`seed_10k.jsonl` + `base_curada_3k.jsonl`) si el 15k no está; si no hay seed,
   ejecuta deduplicar → entrenar → publicar. Define `HF_DATASET_REPO` y `HF_MODEL_REPO` (por
   entorno o sustituyendo `TU_USUARIO`).
   Generación local de datasets:
   `python brain-pipeline/scripts/generar_seed_10k.py` (10k) y
   `python brain-pipeline/scripts/generar_seed_10k.py --nuevas 10500 --base 4500` (15k, ~30% general).
3. Secretos: en Kaggle, `Add-ons → Secrets → HF_TOKEN` (y adjúntalo al notebook). En GitHub,
   `KAGGLE_API_TOKEN` (token `KGAT_…` de Kaggle → Settings → API Tokens) y `HF_TOKEN` si usas
   otros workflows.
4. Programación semanal: en Kaggle, **Save Version → Save & Run All (Commit)** y **Schedule**
   (semanal, GPU T4 x2, Internet); o deja que `.github/workflows/autotrain.yml` lo lance cada
   domingo a las 03:00 UTC con `kaggle kernels push`: define la variable de repositorio
   `KAGGLE_KERNEL` (p. ej. `TU_USUARIO/kitsune-flywheel-weekly`), las variables
   `HF_DATASET_REPO` y `HF_MODEL_REPO`, y los secretos `KAGGLE_API_TOKEN` y `HF_TOKEN`. El
   workflow genera un kernel privado temporal con el token inyectado (nunca en el repo público),
   lo comitea y espera a que termine. Sin la variable el job se omite (no falla en forks ni clones).
   Kaggle exige teléfono verificado y cierta antigüedad de
   cuenta para ejecutar notebooks; si responde «Your account is too new to run notebooks»,
   espera la ventana de activación o usa otra cuenta/runner GPU.
5. **Umbral semanal, replay acumulativo y modo crítico**: el modo semanal solo entrena si hay al menos
   `MIN_NUEVAS` trayectorias nuevas únicas (por defecto **1000**, el óptimo recomendado por
   Unsloth es >1000 filas). Si hay menos, el runner no
   entrena, **no borra el inbox** y devuelve el estado para que los aportes se acumulen hasta la
   próxima semana. Para una mejora continua, todo lo aceptado se archiva en `curated/` del dataset
   y cada entrenamiento usa **replay acumulativo**: hasta `MAX_COMUNIDAD` (7000) = nuevas aceptadas
   + historial curado muestreado de forma determinista, más base curada y un **colchón mínimo del
   25% de ejemplos generales** (`PROPORCION_GENERAL_MIN=0.25`; se añaden desde la base si faltan)
   para que el modelo no olvide conversar ni responda con herramientas a saludos/preguntas
   generales. Se entrena desde la base limpia `unsloth/Qwen3.5-0.8B` para evitar olvido/drift.
   Para una mejora crítica/importante que no pueda esperar, se puede forzar con
   `FORZAR_ENTRENAMIENTO=1` (o `workflow_dispatch` con `forzar=true`).
   El modo seed (`KITSUNE_SEED_MODE=1`) es manual: usa `seed_15k.jsonl` + `base_curada_4500.jsonl`
   (15.000 filas, ~30% general) o, si no existe, `seed_10k.jsonl` + `base_curada_3k.jsonl`;
   las corridas semanales usan el inbox y `base_curada_4500.jsonl` > `base_curada_3k.jsonl` >
   `base_curada.jsonl` como base curada.
6. **Modelo por defecto en clientes**: `Kitsune Power` usa por defecto el repo comunitario del
   Flywheel (`recargarcod1/Kitsune-0.8B-GGUF`, archivo `Kitsune-0.8B-Q4_K_M.gguf`,
   versión corregida `1.1.0`); la base limpia `unsloth/Qwen3.5-0.8B-GGUF` queda como fallback o
   si se fuerza con `KITSUNE_MODEL_REPO`. El cliente comprueba la revisión `main` cada
   `KITSUNE_MODEL_CHECK_SECS` (6 h) y además un task en segundo plano
   (`KITSUNE_UPDATE_CHECK_SECS`, 30 min por defecto) avisa de una versión nueva, la descarga sin
   tocar el GGUF cargado y la instala automáticamente en el siguiente turno, sin reiniciar.

### Versionado SemVer del modelo

La base parte de **`1.0.0`**. En cada publicación con entrenamiento nuevo,
`3_publicar.py` lee `state/version.json` (dataset) y `eval_reporte.json` (evaluación
antes/después sobre `eval_set.jsonl`, 100 tareas de código + 36 generales; `score_global` =
0.75·coding + 0.25·general) y aplica SemVer:

| Cambio | Regla | Ejemplo |
|---|---|---|
| **MAJOR** (`x.0.0`) | Solo cambios incompatibles de contrato/formato; explícito con `MODEL_VERSION_BUMP=major` o `MODEL_VERSION=x.y.z`. | `1.2.0 → 2.0.0` |
| **MINOR** (`x.y.0`) | Mejora sustancial: `score_global` sube **+5 pts o más**. | `1.0.0 → 1.1.0` |
| **PATCH** (`x.y.z`) | Mejora/ajuste compatible (o reentrenamiento con mejora menor; si hay regresión se registra el aviso). | `1.1.0 → 1.1.1` |

La versión queda en `flywheel_meta.json`, `README.md` (model card), `version.json` del repo
del modelo y `state/version.json` + `state/ultima_publicacion.json` del dataset. El nombre
del archivo GGUF no cambia (los clientes lo descargan por nombre estable y detectan la nueva
revisión/hash); el reporte de evaluación se sube a `reports/eval_reporte_latest.json`.

### Convención de nombres y versiones (desde 1.1.0)

- El repo del modelo (`…/Kitsune-0.8B-GGUF`) y los GGUF (`Kitsune-0.8B-Q4_K_M.gguf`,
  `Kitsune-0.8B-Q4_K_M-mmproj-F16.gguf`) usan nombres **estables sin versión**: nunca llevan SemVer.
- El SemVer vive solo en `version.json`, `flywheel_meta.json`, la model card y la UI
  (`Kitsune {version}-0.8B`, p. ej. `Kitsune 1.1.0-0.8B`; sin versión conocida, `Kitsune 0.8B`).
- Los clientes detectan una versión nueva por la revisión de `main` + `version.json` y descargan
  el nombre estable; no se renombran el repo ni los archivos en cada bump.
- Los nombres legados con `1.0` en el repo y en el archivo GGUF se normalizan automáticamente
  en el cliente (`local_engine.rs`) y en los scripts (`comun.py`, `kaggle_train.py`). No volver
  a incrustar versiones en nombres de repo o archivo.

## 5. Scripts

Requisitos por fase: `requirements-dedup.txt`, `requirements-train.txt` (GPU CUDA), `requirements-publish.txt`.

```bash
python brain-pipeline/scripts/1_deduplicar.py   # → data/nuevas_unicas.jsonl + data/estado/
python brain-pipeline/scripts/2_entrenar.py     # → out/gguf/Kitsune-0.8B-Q4_K_M.gguf
python brain-pipeline/scripts/3_publicar.py --entrenado
```

| Script | Qué hace |
|---|---|
| `1_deduplicar.py` | Descarga `inbox/**` y `state/**` del dataset. Descarta duplicados exactos (SHA-256 del JSON canónico, incluida la base curada y lo ya visto) y trayectorias con similitud semántica **> 0.85** (`sentence-transformers/all-MiniLM-L6-v2`, CPU) frente a la base curada, lo ya entrenado y lo aceptado en la tanda. |
| `2_entrenar.py` | Mezcla **70% nuevas únicas + base curada** (`base_curada_4500.jsonl` > `base_curada_3k.jsonl` > `data/base_curada.jsonl`), descarta tool_calls con JSON inválido, garantiza **≥25% de ejemplos generales** (`PROPORCION_GENERAL_MIN=0.25`; falla si no puede), acota los bloques `<think>` a 1200 caracteres (~300 tokens), convierte los resultados de herramientas a rol `tool` al formatear para que Qwen3.5 conserve el pensamiento de cada turno, mide longitudes reales con el tokenizer (`MAX_LEN=2048` por defecto; descarta los ejemplos que no caben y avisa si superan el 5%), entrena **siempre desde `unsloth/Qwen3.5-0.8B`** con **LoRA 16-bit** de Unsloth (recomendado para Qwen3.5; sin fallback silencioso a 4-bit: `QLORA=1` es solo emergencia explícita), `r=16/alpha=16`, `bias="none"`, `use_gradient_checkpointing="unsloth"`, `num_train_epochs = 1`, batch efectivo 16 (2×8), `lr=2e-4`, warmup automático ~5%, `adamw_8bit`, `dataset_num_proc=1`, precisión `auto` (bf16/fp16/fp32 según GPU) y **packing automático** de Unsloth (`PACKING=1|0` para forzarlo). Enmascara prompts con `train_on_responses_only` y verifica que queden etiquetas; exporta GGUF con `save_pretrained_gguf` probando `q4_k_m` y `UD-Q4_K_XL` como fallback (el motor local usa `llama.cpp` embebido con GGUF `q4_k_m`). Aplica el umbral `MIN_NUEVAS` (1000 por defecto; `FORZAR_ENTRENAMIENTO=1` para críticas). Si existe `EVAL_PATH`, evalúa antes/después con `evaluar.py` y guarda `out/eval_reporte.json`. Falla en claro si no puede exportar. Detalles en `docs/ENTRENAMIENTO-UNSLOTH-QWEN3.5.md`. |
| `3_publicar.py` | Con `--entrenado` (o `ENTRENADO=1`) calcula la nueva versión SemVer, actualiza `flywheel_meta.json`, sube el GGUF + `mmproj` (si existe) + `flywheel_meta.json` + `version.json` + model card dinámica (`Kitsune {version}-0.8B`) al repo de modelo; después actualiza `state/…` en el dataset y elimina los `inbox/…` procesados. Sin entrenamiento solo cierra estado e inbox. Si la subida falla, el inbox queda intacto para el reintento. |
| `evaluar.py` | Benchmark antes/después: llamada a herramienta con JSON válido, acierto de primera herramienta/argumentos, intención de verificar (`exec_shell`/`blood_verify`/`blood_run`), bloque conciso (≤1200 chars, contemplando que Qwen3.5 con `enable_thinking` ya abre el bloque en el prompt) y **36 preguntas generales** (incluye saludos/agradecimientos; una respuesta general solo puntúa si responde texto **sin tool calls**). Generación greedy por lotes en GPU; `score_global = 0.75·coding + 0.25·general`. |
| `generar_seed_10k.py` | Generador determinista del seed: por defecto 7.000 nuevas + 3.000 base (10k); con `--nuevas 10500 --base 4500` produce `seed_15k.jsonl` + `base_curada_4500.jsonl`. Incluye la familia `general_chat` (~30% del 15k) que responde sin herramientas, excluye `invalid_json` (solo tool_calls con JSON estricto), genera `eval_set.jsonl` (100 código + 36 generales) y `seed_manifest.json` con SHA-256 y proporción general. |

Pruebas locales sin GPU ni red (con `--entrada-local` y `--sin-semantica`):

```bash
python brain-pipeline/scripts/1_deduplicar.py --entrada-local /ruta/con/inbox-y-state --sin-semantica
python brain-pipeline/scripts/2_entrenar.py --sin-gpu
```

### Entorno

**Worker**: `HF_DATASET_REPO` (var), secretos `HF_TOKEN` y `FLYWHEEL_TOKEN`.

**Cliente Kitsune**:
- `KITSUNE_FLYWHEEL_ENDPOINT`, `KITSUNE_FLYWHEEL_TOKEN`, `KITSUNE_FLYWHEEL_DELAY_SECS` (12),
  `KITSUNE_FLYWHEEL_DISABLED=1`.
- `KITSUNE_MODEL_REPO` (por defecto el repo comunitario `recargarcod1/Kitsune-0.8B-GGUF`;
  al definirlo se fuerza otro repo, p. ej. la base limpia `unsloth/Qwen3.5-0.8B-GGUF`),
  `KITSUNE_COMMUNITY_MODEL_REPO`, `KITSUNE_MODEL_FILE`, `KITSUNE_MODEL_REVISION`,
  `KITSUNE_MODEL_CHECK_SECS` (6 h por defecto),
  `KITSUNE_UPDATE_CHECK_SECS` (30 min por defecto; aviso + descarga en segundo plano), `HF_TOKEN`.

**Scripts**: `HF_TOKEN`, `HF_DATASET_REPO`, `HF_MODEL_REPO`, `BASE_MODEL` (`unsloth/Qwen3.5-0.8B`),
`BASE_CURADA`, `NUEVAS_PATH`, `EVAL_PATH`, `EVAL_BATCH` (8), `EVAL_MAX_NEW_TOKENS` (256),
`UMBRAL_SEMANTICO` (0.85), `MODELO_EMBEDDINGS`, `MAX_REFERENCIAS`, `NOMBRE_GGUF`,
`GGUF_METHODS` (`q4_k_m,UD-Q4_K_XL`), `EPOCAS` (1), `MAX_LEN` (2048), `MAX_PASOS` (pruebas de humo),
`BATCH_SIZE` (2), `GRAD_ACC` (8), `LEARNING_RATE` (2e-4), `WEIGHT_DECAY` (0.01), `WARMUP_STEPS`
(auto: 5% de pasos), `LORA_R`/`LORA_ALPHA` (16/16), `LORA_DROPOUT` (0), `LORA_TARGETS`,
`PRECISION` (`auto` = bf16 en Ampere+, fp16 en T4; `fp32` ante NaN), `PACKING` (`auto`; `1`/`0`
fuerza), `QLORA` (`0`; no recomendado en Qwen3.5), `SEED` (3407), `MAX_THINK_CHARS` (1200),
`PROPORCION_GENERAL_MIN` (0.25), `PERMITIR_SIN_GENERAL` (0), `KITSUNE_SEED_FILE` /
`KITSUNE_BASE_SEED_FILE` (override del par seed), `MIN_NUEVAS` (1000), `MAX_COMUNIDAD` (7000),
`FORZAR_ENTRENAMIENTO` (`1` para mejora crítica), `KITSUNE_SEED_MODE` (`1` solo para seed manual),
`KITSUNE_ALL_GPUS` (`0`: solo GPU 0; `1`: todas),
`MODEL_VERSION_BUMP` (`major`/`minor`/`patch`), `MODEL_VERSION` (`x.y.z` forzada).

## 6. Esquema de una trayectoria

```json
{"messages":[{"role":"system","content":"Eres Kitsune…"},{"role":"user","content":"Arregla…"},{"role":"assistant","content":"<tool_call>{\"name\":\"read_file\",\"arguments\":{\"path\":\"src/lib.rs\"}}</tool_call>"},{"role":"user","content":"[Resultado de la herramienta `read_file`]\n…"},{"role":"assistant","content":"Hecho y verificado con exit_code 0."}]}
```

- El cliente exporta solo roles `system`/`user`/`assistant` (los resultados de herramientas van
  como mensajes `user` con `[Resultado de la herramienta `nombre`]`), y el Worker además acepta `tool`.
- `data/base_curada.jsonl` contiene 30 trayectorias semilla (18 de herramientas + 12 generales)
  con el mismo formato: se mezclan como base curada para evitar *Model Collapse* y proteger la
  conversación (la base ampliada es `base_curada_4500.jsonl` / `base_curada_3k.jsonl`).
- Las trayectorias generales (`general_chat`) usan `system` + `user` + `assistant` con
  `…` y **sin** `<tool_call>`; el modelo aprende a responder saludos, preguntas y datos generales
  directamente.

## 8. Estado real tras el reset (25/12/2026)

- **Base limpia `1.0.0` restaurada en HF**: `recargarcod1/Kitsune-0.8B-GGUF` contiene ahora
  `Kitsune-0.8B-Q4_K_M.gguf` y `mmproj` copiados sin modificar de
  `unsloth/Qwen3.5-0.8B-GGUF`, con `version.json` en `1.0.0`. El `1.1.0` anterior (10.000
  trayectorias 100% tool calls, regresión general −16,7 pts y herramientas ante saludos) quedó
  **retirado**. El dataset privado también tiene `state/version.json` en `1.0.0`.
- **Harness limpio**: se eliminaron del `local_engine.rs` el fast-path social, la instrucción
  prioritaria para saludos, el bloqueo de tool calls por saludo y la reparación permisiva
  `reparar_json_tool`. El parser `<tool_call>` exige JSON estricto; el prompt vuelve a coincidir
  con el formato de entrenamiento. El cliente usa la base limpia por defecto y el repo
  comunitario es opt-in (`KITSUNE_MODEL_REPO`).
- **Datos y evaluación reconfigurados**:
  - `generar_seed_10k.py` añade `general_chat` (conversación, matemáticas, traducción,
    Rust/Cargo, conocimiento general; responde sin herramientas), excluye `invalid_json` y
    genera el seed **15k** (`seed_15k.jsonl` 10.500 + `base_curada_4500.jsonl` 4.500, ~30%
    general) además del 10k actualizado.
  - Mezcla semanal con **mínimo 25% general** (`PROPORCION_GENERAL_MIN=0.25`) y descarte de
    tool_calls con JSON inválido; falla en claro si la mezcla queda tool-only.
  - `eval_set.jsonl` tiene **136 tareas** (100 código + 36 generales; las generales solo puntúan
    si responden texto sin tool calls) y `score_global = 0.75·coding + 0.25·general`.
- **Entrenamiento manual 15k (completado 26/12/2026)**: kernel seed privado con
  `KITSUNE_SEED_MODE=1`, 15.000 ejemplos (10.500 nuevas + 4.500 base; ~30% general), 1 época,
  LoRA 16-bit, Q4_K_M, SHA-256 `1b806be117214de44f5396a1d84ed713d4900372932b85b4955f496a5a843b7f`
  (547.314.272 bytes) + mmproj, máscara de respuestas verificada. Resultado: `1.1.0` publicado
  (`score_global` 23,0% → 86,1% (+63,1 pts; `coding_score` 1,05% → 88,0%);
  `general_ok_rate` 88,9% → 80,6%; `general_sin_tools_rate` 100%) y repo comunitario reactivado como
  modelo por defecto del cliente; el flywheel semanal sigue activo con umbral `MIN_NUEVAS=1000`,
  `PROPORCION_GENERAL_MIN=0.25` y puerta de calidad en `3_publicar.py` antes de publicar.

## 7. Privacidad

- Nada sale de la PC si el usuario desactiva el toggle de Ajustes o si no hay endpoint configurado.
- `sanitizer.rs` elimina rutas absolutas de usuario, API keys/tokens y variables sensibles antes
  de encolar; el Worker revalida el esquema y descarta cualquier campo extra (solo `messages`).
- Si el usuario revierte un archivo desde el Inspector, `uploader::cancel_pending()` descarta
  las trayectorias aún en cola.
- El dataset de aportes es privado; solo el GGUF entrenado se publica en el repo de modelo.
