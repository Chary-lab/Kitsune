# Kitsune Power · Data Flywheel (`brain-pipeline/`)

Ciclo autónomo de mejora semanal para **Kitsune 1.0.0-0.8B**, el modelo local gratuito que
sirve el host embebido **Kitsune Power** (`llama.cpp` embebido + GGUF) dentro del binario de Kitsune.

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
                     3_publicar.py    → sube `Kitsune-1.0-0.8B-Q4_K_M.gguf` a HF,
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
| Repo público del GGUF | `TU_USUARIO/Kitsune-1.0-0.8B-GGUF` | `HF_MODEL_REPO` y clientes `KITSUNE_MODEL_REPO` |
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
   `TU_USUARIO/Kitsune-1.0-0.8B-GGUF` en Hugging Face. Sube `data/base_curada.jsonl` (raíz) y
   `pipeline/scripts/*.py` al dataset (o deja que lo haga tu primer despliegue).
2. Notebook/kernel de Kaggle: usa `brain-pipeline/kaggle/kaggle_train.py` y
   `brain-pipeline/kaggle/kernel-metadata.json` (`enable_gpu`, `enable_internet`, `is_private`).
   El script instala Unsloth/TRL/PEFT/accelerate, descarga `base_curada.jsonl`,
   `seed_10k.jsonl`, `base_curada_3k.jsonl`, `eval_set.jsonl`, `state/**` y `pipeline/scripts/`
   del dataset privado. Si existen los ficheros semilla usa el modo seed (7.000 nuevas + 3.000
   base curada, sin dedup del inbox); si no, ejecuta deduplicar → entrenar → publicar. Define
   `HF_DATASET_REPO` y `HF_MODEL_REPO` (por entorno o sustituyendo `TU_USUARIO`).
   Para generar el seed localmente: `python brain-pipeline/scripts/generar_seed_10k.py`.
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
   + historial curado muestreado de forma determinista, más 30 % de base curada; se entrena desde
   la base limpia `unsloth/Qwen3.5-0.8B` para evitar olvido/drift. `curated/seed_10k.jsonl` es el
   historial inicial que respalda al `1.1.0`. Para una mejora crítica/importante que no pueda
   esperar, se puede forzar con `FORZAR_ENTRENAMIENTO=1` (o `workflow_dispatch` con `forzar=true`).
   El seed beta de 10k (`seed_10k.jsonl` + `base_curada_3k.jsonl`) solo se usa con
   `KITSUNE_SEED_MODE=1`; las corridas semanales usan el inbox y `base_curada_3k.jsonl` como base
   curada.
6. **Auto-actualización en clientes**: el motor local usa por defecto el repo comunitario
   (`Kitsune-1.0-0.8B-GGUF`) y descarga `Kitsune-1.0-0.8B-Q4_K_M.gguf`; si el repo aún no tiene
   GGUF o falla, cae a la base `unsloth/Qwen3.5-0.8B-GGUF`. El cliente comprueba la revisión
   `main` cada `KITSUNE_MODEL_CHECK_SECS` (6 h) y además un task en segundo plano
   (`KITSUNE_UPDATE_CHECK_SECS`, 30 min por defecto) avisa de una versión nueva, la descarga sin
   tocar el GGUF cargado y la instala automáticamente en el siguiente turno, sin reiniciar.

### Versionado SemVer del modelo

La base parte de **`1.0.0`**. En cada publicación con entrenamiento nuevo,
`3_publicar.py` lee `state/version.json` (dataset) y `eval_reporte.json` (evaluación
antes/después sobre `eval_set.jsonl`, 100 tareas de código + 12 generales) y aplica SemVer:

| Cambio | Regla | Ejemplo |
|---|---|---|
| **MAJOR** (`x.0.0`) | Solo cambios incompatibles de contrato/formato; explícito con `MODEL_VERSION_BUMP=major` o `MODEL_VERSION=x.y.z`. | `1.2.0 → 2.0.0` |
| **MINOR** (`x.y.0`) | Mejora sustancial: `score_global` sube **+5 pts o más**. | `1.0.0 → 1.1.0` |
| **PATCH** (`x.y.z`) | Mejora/ajuste compatible (o reentrenamiento con mejora menor; si hay regresión se registra el aviso). | `1.1.0 → 1.1.1` |

La versión queda en `flywheel_meta.json`, `README.md` (model card), `version.json` del repo
del modelo y `state/version.json` + `state/ultima_publicacion.json` del dataset. El nombre
del archivo GGUF no cambia (los clientes lo descargan por nombre estable y detectan la nueva
revisión/hash); el reporte de evaluación se sube a `reports/eval_reporte_latest.json`.

## 5. Scripts

Requisitos por fase: `requirements-dedup.txt`, `requirements-train.txt` (GPU CUDA), `requirements-publish.txt`.

```bash
python brain-pipeline/scripts/1_deduplicar.py   # → data/nuevas_unicas.jsonl + data/estado/
python brain-pipeline/scripts/2_entrenar.py     # → out/gguf/Kitsune-1.0-0.8B-Q4_K_M.gguf
python brain-pipeline/scripts/3_publicar.py --entrenado
```

| Script | Qué hace |
|---|---|
| `1_deduplicar.py` | Descarga `inbox/**` y `state/**` del dataset. Descarta duplicados exactos (SHA-256 del JSON canónico, incluida la base curada y lo ya visto) y trayectorias con similitud semántica **> 0.85** (`sentence-transformers/all-MiniLM-L6-v2`, CPU) frente a la base curada, lo ya entrenado y lo aceptado en la tanda. |
| `2_entrenar.py` | Mezcla **70% nuevas únicas + 30% base curada** (`base_curada_3k.jsonl` en modo semanal, `data/base_curada.jsonl` como fallback), acota los bloques `…` a 1200 caracteres (~300 tokens), convierte los resultados de herramientas a rol `tool` al formatear para que Qwen3.5 conserve el pensamiento de cada turno, entrena **siempre desde `unsloth/Qwen3.5-0.8B`** con LoRA 16-bit de Unsloth (recomendado para Qwen3.5; fallback automático a 4-bit, `num_train_epochs = 1`) y exporta GGUF con `save_pretrained_gguf` probando `q4_k_m` y `UD-Q4_K_XL` como fallback (el motor local usa `llama.cpp` embebido con GGUF `q4_k_m`). Aplica el umbral `MIN_NUEVAS` (1000 por defecto; `FORZAR_ENTRENAMIENTO=1` para críticas). Si existe `EVAL_PATH`, evalúa antes/después con `evaluar.py` y guarda `out/eval_reporte.json`. Falla en claro si no puede exportar. |
| `3_publicar.py` | Con `--entrenado` (o `ENTRENADO=1`) calcula la nueva versión SemVer, actualiza `flywheel_meta.json`, sube el GGUF + `mmproj` (si existe) + `flywheel_meta.json` + `version.json` + model card dinámica (`Kitsune {version}-0.8B`) al repo de modelo; después actualiza `state/…` en el dataset y elimina los `inbox/…` procesados. Sin entrenamiento solo cierra estado e inbox. Si la subida falla, el inbox queda intacto para el reintento. |
| `evaluar.py` | Benchmark antes/después: llamada a herramienta con JSON válido, acierto de primera herramienta/argumentos, intención de verificar (`exec_shell`/`blood_verify`/`blood_run`), bloque `…` conciso (≤1200 chars, contemplando que Qwen3.5 con `enable_thinking` ya abre el bloque en el prompt) y no regresión en preguntas generales. Generación greedy por lotes en GPU. |
| `generar_seed_10k.py` | Generador determinista del seed: 7.000 trayectorias nuevas (todas las familias) + 3.000 base curada (familias limpias) + `eval_set.jsonl` (100 código + 12 generales), con validación de esquema/JSON y manifiesto SHA-256. |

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
- `KITSUNE_MODEL_REPO` (por defecto repo comunitario; fallback base `unsloth/Qwen3.5-0.8B-GGUF`),
  `KITSUNE_MODEL_FILE`, `KITSUNE_MODEL_REVISION`, `KITSUNE_MODEL_CHECK_SECS` (6 h por defecto),
  `KITSUNE_UPDATE_CHECK_SECS` (30 min por defecto; aviso + descarga en segundo plano), `HF_TOKEN`.

**Scripts**: `HF_TOKEN`, `HF_DATASET_REPO`, `HF_MODEL_REPO`, `BASE_MODEL` (`unsloth/Qwen3.5-0.8B`),
`BASE_CURADA`, `NUEVAS_PATH`, `EVAL_PATH`, `EVAL_BATCH` (8), `EVAL_MAX_NEW_TOKENS` (256),
`UMBRAL_SEMANTICO` (0.85), `MODELO_EMBEDDINGS`, `MAX_REFERENCIAS`, `NOMBRE_GGUF`,
`GGUF_METHODS` (`q4_k_m,UD-Q4_K_XL`), `EPOCAS` (1), `MAX_LEN`, `MAX_PASOS` (pruebas de humo),
`MIN_NUEVAS` (1000), `MAX_COMUNIDAD` (7000), `FORZAR_ENTRENAMIENTO` (`1` para mejora crítica), `KITSUNE_SEED_MODE`
(`1` solo para la beta seed 10k),
`MODEL_VERSION_BUMP` (`major`/`minor`/`patch`), `MODEL_VERSION` (`x.y.z` forzada).

## 6. Esquema de una trayectoria

```json
{"messages":[{"role":"system","content":"Eres Kitsune…"},{"role":"user","content":"Arregla…"},{"role":"assistant","content":"<tool_call>{\"name\":\"read_file\",\"arguments\":{\"path\":\"src/lib.rs\"}}</tool_call>"},{"role":"user","content":"[Resultado de la herramienta `read_file`]\n…"},{"role":"assistant","content":"Hecho y verificado con exit_code 0."}]}
```

- El cliente exporta solo roles `system`/`user`/`assistant` (los resultados de herramientas van
  como mensajes `user` con `[Resultado de la herramienta `nombre`]`), y el Worker además acepta `tool`.
- `data/base_curada.jsonl` contiene 18 trayectorias semilla con el mismo formato: se mezclan
  siempre al 30% para evitar *Model Collapse* (la base ampliada del seed es
  `base_curada_3k.jsonl`).

## 8. Estado real de la beta (25/12/2026)

- **Publicado**: `recargarcod1/Kitsune-1.0-0.8B-GGUF` versión **`1.1.0`** (base `1.0.0` →
  mejora `+59.4 pts` en `score_global` ⇒ bump MINOR).
- **Archivos**: `Kitsune-1.0-0.8B-Q4_K_M.gguf` (547,314,272 bytes),
  `Kitsune-1.0-0.8B-Q4_K_M-mmproj-F16.gguf` (204,986,784 bytes), `README.md`,
  `flywheel_meta.json`, `version.json`, `eval_reporte.json`.
  SHA-256 del GGUF principal: `606832fde6d56c1d71e34cae193672e65ee7b54fa57227d65f752e4042cb8540`.
- **Entrenamiento**: 7.000 nuevas + 3.000 base curada = 10.000 trayectorias, 1 época, 625 pasos,
  T4 x2, `train_loss 0.0623` (en la corrida fp32 de la beta).
- **Evaluación (112 tareas)**: antes `score_global 0.125` (0 % tool calls, 0 % JSON válido,
  83,3 % generales) → después **`0.7192`** (100 % tool calls, 100 % JSON válido, 100 % primera
  herramienta, 100 % argumentos, 19 % verificación en el primer turno, 66,7 % generales).
  `think_ok` de esa corrida quedó en 0 por un bug de medición del evaluador (la plantilla
  Qwen3.5 ya abre el bloque en el prompt); `evaluar.py` ya lo contempla para las próximas.
  Aviso: hay una regresión de −16,7 pts en preguntas generales; las próximas tandas deberían
  incluir respuestas directas/QA general para equilibrar.
- **Dataset privado**: `state/version.json` (`1.1.0`), `state/ultima_publicacion.json`,
  `reports/eval_reporte_latest.json`, `seed_10k.jsonl`, `base_curada_3k.jsonl`,
  `eval_set.jsonl`, `curated/seed_10k.jsonl` (historial acumulativo inicial) y
  `pipeline/scripts/*.py`.
- **Autonomía**: el cliente `Kitsune Power` ya usa `llama.cpp` embebido, GGUF Q4_K_M (~533–547 MB),
  apagado al cambiar a un modelo de API, aviso + descarga en segundo plano de nuevas versiones y
  fallback a la base `1.0.0`. El workflow semanal está configurado con kernel privado y umbral de
  1.000 trayectorias; falta hacer un disparo de prueba completo del workflow.

## 7. Privacidad

- Nada sale de la PC si el usuario desactiva el toggle de Ajustes o si no hay endpoint configurado.
- `sanitizer.rs` elimina rutas absolutas de usuario, API keys/tokens y variables sensibles antes
  de encolar; el Worker revalida el esquema y descarta cualquier campo extra (solo `messages`).
- Si el usuario revierte un archivo desde el Inspector, `uploader::cancel_pending()` descarta
  las trayectorias aún en cola.
- El dataset de aportes es privado; solo el GGUF entrenado se publica en el repo de modelo.
