# Kitsune Power · Data Flywheel (`brain-pipeline/`)

Ciclo autónomo de mejora semanal para **Kitsune 1.0 0.8B**, el modelo local gratuito que
sirve el host embebido **Kitsune Power** (`mistralrs` + GGUF) dentro del binario de Kitsune.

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
                                        desde `unsloth/Qwen3.5-0.8B` → GGUF `UD-Q4_K_XL`/`q4_k_m`
                     3_publicar.py    → sube `Kitsune-1.0-0.8B-UD-Q4_K_XL.gguf` a HF,
                                        actualiza estado y limpia el inbox
                                            │
                                            ▼
                     repo HF del modelo (`KITSUNE_MODEL_REPO`) ──► los clientes detectan la
                     nueva revisión de `main` y descargan el GGUF automáticamente
```

## 1. Qué aporta cada pieza del cliente

| Archivo (en `crates/kitsune-desktop/src/`) | Función |
|---|---|
| `ai/local_engine.rs` | Motor nativo `mistralrs`: **instalación silenciosa en segundo plano** al elegir Kitsune Power (`warm_up`: descarga con tamaño total, porcentaje y ETA visible en la barra superior y en Ajustes → Preferencias, y carga en memoria), caché en `<state_dir>/models/`, detección silenciosa de GPU NVIDIA/Metal (features `gpu-cuda` / `gpu-metal`; por defecto CPU multihilo), streaming con herramientas y freno anti-bucle de 300 tokens en `…`. |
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
   El script instala Unsloth/TRL/PEFT/accelerate, descarga `base_curada.jsonl` y
   `pipeline/scripts/` del dataset privado, ejecuta deduplicar → entrenar → publicar y sube
   `Kitsune-1.0-0.8B-UD-Q4_K_XL.gguf` a tu repo de modelo. Define `HF_DATASET_REPO` y
   `HF_MODEL_REPO` (por entorno o sustituyendo `TU_USUARIO`).
3. Secretos: en Kaggle, `Add-ons → Secrets → HF_TOKEN` (y adjúntalo al notebook). En GitHub,
   `KAGGLE_API_TOKEN` (token `KGAT_…` de Kaggle → Settings → API Tokens) y `HF_TOKEN` si usas
   otros workflows.
4. Programación semanal: en Kaggle, **Save Version → Save & Run All (Commit)** y **Schedule**
   (semanal, GPU T4 x2, Internet); o deja que `.github/workflows/autotrain.yml` lo lance cada
   domingo a las 03:00 UTC con `kaggle kernels push -p brain-pipeline/kaggle`: define la
   variable de repositorio `KAGGLE_KERNEL` (p. ej. `TU_USUARIO/kitsune-flywheel-weekly`) y el
   secreto `KAGGLE_API_TOKEN`; sin la variable el job se omite. Kaggle exige teléfono verificado y cierta antigüedad de
   cuenta para ejecutar notebooks; si responde «Your account is too new to run notebooks»,
   espera la ventana de activación o usa otra cuenta/runner GPU.
5. Tras el primer GGUF publicado, los clientes pueden apuntar al repo comunitario con
   `KITSUNE_MODEL_REPO=TU_USUARIO/Kitsune-1.0-0.8B-GGUF` (descarga
   `Kitsune-1.0-0.8B-UD-Q4_K_XL.gguf` y se actualiza al cambiar la revisión `main`).

## 5. Scripts

Requisitos por fase: `requirements-dedup.txt`, `requirements-train.txt` (GPU CUDA), `requirements-publish.txt`.

```bash
python brain-pipeline/scripts/1_deduplicar.py   # → data/nuevas_unicas.jsonl + data/estado/
python brain-pipeline/scripts/2_entrenar.py     # → out/gguf/Kitsune-1.0-0.8B-UD-Q4_K_XL.gguf
python brain-pipeline/scripts/3_publicar.py --entrenado
```

| Script | Qué hace |
|---|---|
| `1_deduplicar.py` | Descarga `inbox/**` y `state/**` del dataset. Descarta duplicados exactos (SHA-256 del JSON canónico, incluida la base curada y lo ya visto) y trayectorias con similitud semántica **> 0.85** (`sentence-transformers/all-MiniLM-L6-v2`, CPU) frente a la base curada, lo ya entrenado y lo aceptado en la tanda. |
| `2_entrenar.py` | Mezcla **70% nuevas únicas + 30% `data/base_curada.jsonl`** (`n_base = round(n_nuevas · 30/70)`), acota los bloques `…` a 1200 caracteres (~300 tokens), entrena **siempre desde `unsloth/Qwen3.5-0.8B`** con LoRA 16-bit de Unsloth (recomendado para Qwen3.5; fallback automático a 4-bit, `num_train_epochs = 1`) y exporta GGUF con `save_pretrained_gguf` probando `UD-Q4_K_XL` y `q4_k_m` como fallback. Falla en claro si no puede exportar. |
| `3_publicar.py` | Con `--entrenado` (o `ENTRENADO=1`) sube el GGUF + `flywheel_meta.json` + model card al repo de modelo; después actualiza `state/…` en el dataset y elimina los `inbox/…` procesados. Sin entrenamiento solo cierra estado e inbox. Si la subida falla, el inbox queda intacto para el reintento. |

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
- `KITSUNE_MODEL_REPO` (repo del GGUF; si no, base `unsloth/Qwen3.5-0.8B-GGUF`),
  `KITSUNE_MODEL_FILE`, `KITSUNE_MODEL_REVISION`, `KITSUNE_TOKENIZER_REPO`,
  `KITSUNE_MODEL_CHECK_SECS` (6 h por defecto), `HF_TOKEN`.

**Scripts**: `HF_TOKEN`, `HF_DATASET_REPO`, `HF_MODEL_REPO`, `BASE_MODEL` (`unsloth/Qwen3.5-0.8B`),
`BASE_CURADA`, `UMBRAL_SEMANTICO` (0.85), `MODELO_EMBEDDINGS`, `MAX_REFERENCIAS`, `NOMBRE_GGUF`,
`GGUF_METHODS` (`UD-Q4_K_XL,q4_k_m`), `EPOCAS` (1), `MAX_LEN`, `MAX_PASOS` (pruebas de humo).

## 6. Esquema de una trayectoria

```json
{"messages":[{"role":"system","content":"Eres Kitsune…"},{"role":"user","content":"Arregla…"},{"role":"assistant","content":"<tool_call>{\"name\":\"read_file\",\"arguments\":{\"path\":\"src/lib.rs\"}}</tool_call>"},{"role":"user","content":"[Resultado de la herramienta `read_file`]\n…"},{"role":"assistant","content":"Hecho y verificado con exit_code 0."}]}
```

- El cliente exporta solo roles `system`/`user`/`assistant` (los resultados de herramientas van
  como mensajes `user` con `[Resultado de la herramienta `nombre`]`), y el Worker además acepta `tool`.
- `data/base_curada.jsonl` contiene 18 trayectorias semilla con el mismo formato: se mezclan
  siempre al 30% para evitar *Model Collapse*.

## 7. Privacidad

- Nada sale de la PC si el usuario desactiva el toggle de Ajustes o si no hay endpoint configurado.
- `sanitizer.rs` elimina rutas absolutas de usuario, API keys/tokens y variables sensibles antes
  de encolar; el Worker revalida el esquema y descarta cualquier campo extra (solo `messages`).
- Si el usuario revierte un archivo desde el Inspector, `uploader::cancel_pending()` descarta
  las trayectorias aún en cola.
- El dataset de aportes es privado; solo el GGUF entrenado se publica en el repo de modelo.
