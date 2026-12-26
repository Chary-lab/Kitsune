# Kitsune — Agent Harness nativo (Rust + GPUI + Glass + Blood)

> **Kitsune = Velocidad · Eficiencia · Autonomía.** Un harness de agentes rápido, frugal en
> tokens y autónomo, con permisos y salvaguardas bajo tu control.

Harness de agentes de código en **Rust puro** con interfaz nativa acelerada por GPU en
**GPUI 0.3 + gpui-component 1.1**, estética **Modern Smoked Glass**, motor agéntico
asíncrono con **streaming SSE** (OpenAI-compatible / NVIDIA NIM / OpenRouter / Anthropic),
herramientas ultrarrápidas del ecosistema **Blood** (`bgrep`, `bfd`, `bjq`,
`blood map/check/test/run`), **acceso a internet** (`web_search` y `web_fetch`, con
conversión HTML→texto, búsqueda DuckDuckGo/Bing y protección SSRF), compresión de salidas, **auto-compactación al 75 %** del
contexto, caché de prompt y autoverificación antes de responder. Incluye skills bajo
demanda (`/skills`, `/skill <nombre>`), memoria persistente, aprendizaje tipo Hermes con
propuestas aprobables, servidores **MCP** (`mcp__servidor__tool`), plugins declarativos y
persistencia local de preferencias y sesiones.

> La app de escritorio (`kitsune-desktop`, binario `kitsune-gui`) fue reescrita de Slint a
> **GPUI + gpui-component**. El crate es autocontenido (sin SQLite ni Slint); `kitsune-core`
> y `kitsune-cli` se conservan para la CLI.
>
> Guía ampliada de interfaz, sesiones, menciones `@` y atajos: [`docs/GUIA-INTERFAZ.md`](docs/GUIA-INTERFAZ.md).

---

## 1. Arranque rápido

Requisitos: Rust estable (`rust-toolchain.toml`), Windows x64 (probado en Windows 11) y los
binarios Blood ya empaquetados en `resources/blood-tools/windows-x64/` (o `KITSUNE_BLOOD_TOOLS`).
El compilador Blood se autodetecta en `.cache/blood-*/bin/blood.exe` (o `KITSUNE_BLOOD_BIN`).
El motor local embebe `llama.cpp` (`llama-cpp-2`): para compilar desde fuentes se necesita
**CMake** y **libclang** (bindgen) visibles (`LIBCLANG_PATH` apuntando a la carpeta de
`libclang.dll`); el instalador ya incluye el binario compilado. Opcionalmente
`--features gpu-cuda` (CUDA Toolkit + MSVC), `gpu-metal` (macOS) o `gpu-vulkan`; si no hay
GPU compatible, el motor usa CPU multihilo automáticamente.

```powershell
# Compilar y probar
cargo build --workspace
cargo test -p kitsune-desktop             # más de 390 tests sin red (motor con proveedor guionado interno, tools, compresor, permisos, menciones @, sesiones/pestañas, descubrimiento de modelos, roles/comportamiento, skills, memoria, propuestas, plugins, MCP, UI, proveedores)

# GUI con API real (NVIDIA NIM): elige el modelo NVIDIA automáticamente si NVIDIA_API_KEY está definida
$env:NVIDIA_API_KEY = "nvapi-..."
.\target\debug\kitsune-gui.exe --workspace "C:\ruta\al\proyecto" --auto-approve

# Prueba EN VIVO del motor contra NVIDIA NIM (streaming + tools + cargo check + caché)
cargo test -p kitsune-desktop live_nvidia -- --ignored --nocapture
```

Opciones de `kitsune-gui`:

| Opción | Efecto |
|---|---|
| `--workspace <dir>` / `-w <dir>` | Workspace inicial (también `KITSUNE_WORKSPACE`). Por defecto: último usado o `%USERPROFILE%\Kitsune`. |
| `--model <id>` / `-m <id>` | Modelo inicial (también `KITSUNE_MODEL`). |
| `--auto-approve` | Inicia en modo Auto-Approve (por defecto `Ask`). |
| `--help`, `--version` | Ayuda / versión. |

Las pruebas internas (`#[cfg(test)]`) usan un proveedor guionado local para ejercitar el
streaming y las tools sin red; la app no ofrece ningún modo simulado al usuario.

### Layout de directorios

| Ruta | Contenido |
|---|---|
| `%USERPROFILE%\.kitsune` (`$HOME/.kitsune` en Unix, o `KITSUNE_HOME`) | Datos globales de la app: `preferences.json` (modelo, proveedores/API keys, overrides, límites, extensiones, ocultos y UI), `sessions.json` (pestañas v2), `skills/`, `commands/`, `memory/`, `proposals/`, `artifacts/` (salidas completas), `blood-store/` (compilador Blood), `models_cache.json`, `providers.json`, `checkpoints.json`, `kitsune.db`, `shims/` y `permissions-audit.jsonl`. |
| `<workspace>\.kitsune` | Configuración del proyecto: `rules/` y reglas (`AGENTS.md`, `KITSUNE.md`…), `skills/`, `commands/`, `memory/`, `mcp.json`, `permissions.json` y `plugins/`. |
| `%USERPROFILE%\Kitsune` | Workspace por defecto (carpeta visible; se crea al arrancar si falta). Se restaura el último workspace elegido si sigue siendo válido. |
| `%LOCALAPPDATA%\Programs\Kitsune` | Directorio de instalación (instalador `kitsune.iss`); nunca se usa como workspace. |

`KITSUNE_HOME` sobreescribe por completo el directorio global de datos (se usa tal cual, sin
migraciones). Al primer arranque con este layout, si `%USERPROFILE%\.kitsune` no existe se migra
el primer legado disponible en este orden: `%APPDATA%\Kitsune`, `%APPDATA%\KitsuneV2`,
`%LOCALAPPDATA%\Kitsune`. En el resto del documento, `<state_dir>` se refiere al directorio
global de datos.

---

## 2. Configuración de API keys, modelos y proveedores

Sin claves, la app arranca en la bienvenida: solo se listan modelos de proveedores con
**API activa** (key en Ajustes/sesión o variable de entorno propia) y con capacidad real
publicada o `capacidad desconocida`. Conecta una API en **Ajustes → Proveedores** o exporta
su variable de entorno, y selecciona el modelo en el composer (`Modelo · … ▾`) o pásalo con
`--model`/`KITSUNE_MODEL`.

| Proveedor | Variable de clave | Base URL (env opcional) | Modelos integrados |
|---|---|---|---|
| **NVIDIA NIM** | `NVIDIA_API_KEY` | `NVIDIA_BASE_URL` (def. `https://integrate.api.nvidia.com/v1`) | `nvidia/nemotron-3.5-lightning-30b-a3b` (defecto NIM), `nvidia/nemotron-3.5-super-vl-120b-a12b` |
| **OpenAI-compatible** | `OPENAI_API_KEY` | `OPENAI_BASE_URL` (def. `https://api.openai.com/v1`) | `gpt-4o-mini`, `gpt-4o` |
| **Anthropic** | `ANTHROPIC_API_KEY` | `ANTHROPIC_BASE_URL` (def. `https://api.anthropic.com`) | `claude-sonnet-4-5`, `claude-haiku-4-5` |
| **OpenRouter** | `OPENROUTER_API_KEY` | `OPENROUTER_BASE_URL` (def. `https://openrouter.ai/api/v1`) | `openrouter/auto` |
| **OpenCode Zen** (pago por uso) | `OPENCODE_API_KEY` | `OPENCODE_BASE_URL` (def. `https://opencode.ai/inference/openai/v1`) | Descubiertos de `https://opencode.ai/inference/v1/models` |
| **OpenCode Go** (suscripción) | `OPENCODE_API_KEY` (compartida; `OPENCODE_GO_API_KEY` opcional) | `OPENCODE_GO_BASE_URL` (def. `https://opencode.ai/inference/go/openai/v1`) | Descubiertos de `https://opencode.ai/inference/go/v1/models` |
| **Endpoint propio** | `KITSUNE_API_KEY` | `KITSUNE_BASE_URL` | `KITSUNE_MODEL=<id>` (se añade al catálogo; `KITSUNE_PROVIDER=anthropic` para Messages API) |

- **Descubrimiento dinámico de modelos**: al guardar una API key (o al arrancar con una key
  en el entorno) Kitsune consulta el catálogo de modelos del proveedor (`GET /models` en
  OpenAI-compatible / NVIDIA NIM / OpenRouter / OpenCode Zen y Go / endpoint propio;
  `GET /v1/models` en Anthropic), filtra modelos no-chat y gratuitos no utilizables fuera
  de OpenCode, y sustituye los modelos de ese proveedor en el catálogo. Los modelos
  aparecen agrupados por API en **Ajustes → Modelos**, en el popover del composer y en
  **Roles**. Botones: `Descubrir modelos` (proveedor seleccionado) y `Actualizar modelos`
  (todos los configurados). `OpenCode Zen` y `OpenCode Go` son servicios distintos de
  OpenCode: Zen es pago por uso con créditos; Go es una suscripción mensual de modelos
  open coding; ambos usan la misma API key `oc_sk_...` y el header estable
  `x-opencode-session` por conversación (para routing y prompt caching).
- **Sub-agentes (`spawn_subagent`)**: usan uno de los modelos con credenciales disponibles
  según el perfil automático **Rápido** (mini/flash/haiku/lightning…), **Equilibrado**
  (sonnet/4o/coder…) o **Inteligente** (opus/gpt-5/pro/r1/120b…), o un modelo explícito fijo.
- **Comportamiento del agente**: **Equilibrado**, **Directo**, **Exhaustivo** o
  **Proactivo**; se inyecta en el prompt de sistema (Ajustes → Comportamiento).
- **Catálogo filtrado y capacidad real**: solo se ofrecen modelos de proveedores con API
  activa; la ventana de contexto es la publicada por el proveedor o por la caché local de
  models.dev (`models_dev_cache.rs`) y, si no se conoce, se muestra como **capacidad
  desconocida** (nunca se inventa una ventana). En **Ajustes → Modelos** cada fila muestra
  `KEY ✓` u `OCULTO` y el botón **Ocultar/Mostrar** permite ocultar modelos de los selectores
  del composer y de Roles; la lista de ocultos se guarda en `preferences.json`.
- Prioridad de selección inicial: `--model` → `KITSUNE_MODEL` → primer modelo con clave
  disponible (NVIDIA si solo está `NVIDIA_API_KEY`) → primero del catálogo.
- **Proveedores conectados por entorno o sesión**: Ajustes → Proveedores muestra la conexión
  efectiva de cada proveedor con la key enmascarada (`••••` + últimos 4), indicando si viene
  de una variable de entorno o de una key guardada en `preferences.json` (con prioridad
  sobre el entorno).
- El catálogo integrado y las ventanas de contexto están en `crates/kitsune-desktop/src/agent/models.rs`;
  el descubrimiento en `agent/discovery.rs`, la caché de metadatos en `agent/models_dev_cache.rs`
  y los perfiles/comportamiento en `agent/roles.rs`.
- **Coste**: se calcula con los tokens reales del proveedor (`input_uncached`, `cache_read`,
  `cache_write`, `output`) y la tabla de precios del modelo. Modelos sin precio público
  configurado (NIM, OpenRouter Auto) muestran `$0.0000`; para un endpoint propio puedes
  definir `KITSUNE_PRICE_INPUT` / `KITSUNE_PRICE_OUTPUT` (USD por 1M de tokens).
- **NVIDIA NIM**: streaming SSE compatible con OpenAI; `stream_options.include_usage` aporta
  tokens y `prompt_tokens_details.cached_tokens` para el HUD de caché. En las pruebas en vivo
  con `nemotron-3.5-lightning` se observaron TTFT ~0.2–1 s, TPS ~70–110 y ~2.1k tokens de
  prefijo servidos desde caché.
- **Contexto visible**: el anillo de contexto de la barra superior abre un panel desplegable
  con el desglose por categorías (archivos, subagentes, pensamiento, shell, imágenes,
  mensajes, catálogo de tools, reglas, skills, memoria, sistema, repo map y MCP). Si el
  modelo no publica ventana, se muestran tokens absolutos sin porcentaje.
- **Skills bajo demanda**: el catálogo (nombre + descripción + cuándo usar) se inyecta en el
  prompt; el cuerpo completo se carga con la tool `skill` o con `/skill <nombre>` desde el
  composer. `/skills` (o `/skill list`) lista las skills disponibles sin enviar nada al
  motor. Fuentes: `.kitsune/skills/**`, skills de plugins habilitados, `.skills/**`,
  `.claude/skills/*/SKILL.md`, `SKILL.md` de raíz y `<state_dir>/skills/**` (globales).
- **Memoria persistente**: recuerdos en Markdown (`.kitsune/memory/` de proyecto y
  `<state_dir>/memory/` global/usuario) consultables/guardados con la tool `memory` y
  gestionables en **Ajustes → Memoria y aprendizaje**.
- **Aprendizaje tipo Hermes**: al cerrar tareas verificadas o mediante `propose_learning`, el
  agente crea propuestas de skill o recuerdo (con detección de secretos y deduplicación);
  el usuario las aprueba o rechaza en **Ajustes → Memoria y aprendizaje**.
- **MCP**: servidores declarados en `.kitsune/mcp.json` (o en plugins) exponen herramientas
  `mcp__servidor__tool` con aprobación en Ask y bloqueo en PLAN.
- **Plugins declarativos**: `.kitsune/plugins/<nombre>/plugin.json` (con `name`, `version`,
  `description`, `enabled`, `commands`, `skills`, `mcp`); si se omiten `commands`/`skills` se
  autodetectan `commands/*.md` y `skills/**`. Las rutas declaradas deben quedar dentro de la
  carpeta del plugin. Los comandos aparecen en `/`, las skills en `/skill` y los servidores
  en MCP.
- **Comandos personalizados**: `.kitsune/commands/*.md` (y `<state_dir>/commands/*.md`) se
  invocan como `/nombre argumentos` y expanden `$ARGUMENTS` / `$1`..`$9`.
- **Selector nativo de carpeta**: en la bienvenida y en Ajustes → Preferencias, «Elegir
  carpeta…» abre el diálogo nativo del sistema (IFileDialog en Windows, `osascript` en
  macOS, `zenity`/`kdialog` en Linux) con fallback al editor de ruta.
- Datos locales: `<state_dir>` = `%USERPROFILE%\.kitsune` (o `KITSUNE_HOME`) guarda
  `preferences.json` con modelo, proveedores/keys, overrides, límites, extensiones, modelos
  ocultos y preferencias de UI; `sessions.json` en formato **v2** con hasta 20 pestañas
  (mensajes, tarjetas de tools, razonamiento, telemetría, checkpoints e Inspector);
  `artifacts/<sesión>/<call>.txt` con salidas completas truncadas; `blood-store/` para el
  compilador Blood; `skills/`, `commands/`, `memory/`, `proposals/` y `models_cache.json`.
  La configuración del proyecto vive en `<workspace>\.kitsune` (`rules/`, `skills/`,
  `commands/`, `memory/`, `mcp.json`, `permissions.json`, `plugins/`). Ver **Layout de
  directorios**.

---

## 2.1 Modo Gratuito Comunitario: Kitsune Power · Kitsune 0.8B + Data Flywheel

- **Cero configuración**: si no hay ninguna API key configurada, Kitsune selecciona solo
  **Kitsune 0.8B** (id `kitsune-0.8b`), servido por el host local embebido
  **Kitsune Power** (`crates/kitsune-desktop/src/ai/local_engine.rs`). Todo corre dentro del
  binario con **`llama.cpp` embebido** (`llama-cpp-2`) + GGUF: no se invocan `ollama`,
  `llama-server` ni ejecutables externos.
- **Catálogo de herramientas (local)**: el motor local inyecta el catálogo de herramientas en el
  prompt solo si está habilitado; sin herramientas activas no se añaden al sistema.
- **Instalación silenciosa y autonomía de recursos**: al elegir Kitsune Power (o si se
  auto-activa sin API keys) descarga y carga el GGUF en segundo plano con progreso/ETA; si se
  cambia a un modelo de API, el motor se apaga y libera RAM/VRAM. Por defecto usa el modelo
  comunitario del Flywheel `recargarcod1/Kitsune-0.8B-GGUF`
  (`Kitsune-0.8B-Q4_K_M.gguf`, versión corregida `1.1.0`) y se auto-actualiza al cambiar
  la revisión `main`. La **base limpia** `unsloth/Qwen3.5-0.8B-GGUF`
  (`Qwen3.5-0.8B-Q4_K_M.gguf`) queda como fallback si el repo comunitario falla o si se fuerza
  con `KITSUNE_MODEL_REPO=unsloth/Qwen3.5-0.8B-GGUF`. Cachea en `<state_dir>/models/` y
  comprueba la revisión `main` cada 6 h.
- **GPU/CPU automático**: detecta NVIDIA (`C:\Windows\System32\nvcuda.dll` / `libcuda.so`) o
  Apple Metal; con el binario compilado con `--features gpu-cuda` (CUDA Toolkit + MSVC),
  `--features gpu-metal` (macOS) o `--features gpu-vulkan`, descarga capas a GPU; si falla o no
  hay GPU, usa CPU multihilo (`llama.cpp` con AVX2/AVX512/NEON). En la prueba limpia en CPU:
  Qwen3.5-0.8B Q4_K_M respondió en ~2,9 s (~35 tok/s).
- **Anti-bucle**: `temperature = 0.6`, `top_p = 0.95`, `top_k = 20`, `min_p = 0.0`,
  `presence_penalty = 1.5`, con pensamiento activado mediante la plantilla Qwen3.5. El bloque
  de pensamiento se limita a **300 tokens**; al excederlo se corta, se cierra el bloque y el turno
  se marca `en_bucle` (se descarta para entrenamiento).
- **Aviso transparente**: indicador sutil `Kitsune Power · Gratis` en la barra superior
  (clic → Ajustes → Preferencias) y toggle **Envío anónimo de mejoras**.
- **Data Flywheel** (`src/flywheel/`): al terminar cada turno, `evaluator.rs` aprueba la
  trayectoria solo si el turno fue `Completed`, sin bucle, sin JSON inválido sin corregir, con
  fricción real (≥2 iteraciones / auto-corrección / encadenamiento de herramientas) y con la
  última verificación después de la última edición en `exit_code 0`. `sanitizer.rs` limpia
  rutas absolutas (`/workspace/…`) y redacta claves/tokens (`<REDACTED>`). `uploader.rs` la
  envía en segundo plano (`tokio::spawn`, 12 s de gracia; si se revierte un archivo desde el
  Inspector se cancela) por JSONL NDJSON al Worker.
- **Fábrica semanal** (`brain-pipeline/` + `.github/workflows/autotrain.yml`): Worker de
  Cloudflare (<60 líneas) → dataset privado de Hugging Face → `1_deduplicar.py` (SHA-256 +
  similitud semántica >85% con `all-MiniLM-L6-v2`) → `2_entrenar.py` (70% nuevas + base curada
  `base_curada_4500.jsonl`/`base_curada_3k.jsonl` con **mínimo 25% de ejemplos generales**
  `PROPORCION_GENERAL_MIN=0.25` y tool_calls solo con JSON válido; Unsloth desde
  `unsloth/Qwen3.5-0.8B`, LoRA 16-bit recomendado por Unsloth para Qwen3.5 (sin fallback a
  4-bit), 1 época, GGUF `q4_k_m` (compatible con el motor embebido `llama.cpp`); evalúa
  antes/después con `evaluar.py` sobre 100 tareas de código + 36 generales) → `3_publicar.py` al
  repo público del modelo (`HF_MODEL_REPO`). Guía obligatoria de entrenamiento:
  [`docs/ENTRENAMIENTO-UNSLOTH-QWEN3.5.md`](docs/ENTRENAMIENTO-UNSLOTH-QWEN3.5.md)
  (`transformers` v5, packing automático, `MAX_LEN=2048`, una T4). La GPU la aporta Kaggle
  (`brain-pipeline/kaggle/kaggle_train.py`, T4 x2 + Unsloth) y el workflow semanal lo lanza
  con `kaggle kernels push`; también se puede programar desde Kaggle. El seed manual
  (`seed_15k.jsonl` = 10.500 nuevas + `base_curada_4500.jsonl` = 4.500 base, ~30% general; o
  `seed_10k.jsonl` + `base_curada_3k.jsonl` para 10k) se genera con
  `brain-pipeline/scripts/generar_seed_10k.py` y solo se usa con `KITSUNE_SEED_MODE=1`.
  **Umbral semanal**: solo entrena si el inbox produce ≥ **1.000 trayectorias nuevas únicas**
  (si no, conserva el inbox para acumular; `FORZAR_ENTRENAMIENTO=1` permite una mejora crítica).
  **Evolución acumulativa**: lo aceptado se archiva en `curated/` y cada semana se entrena con
  replay (nuevas + historial hasta 7000 comunidad + 30 % base 3k) desde la base limpia, para
  evolucionar sin olvidar lo aprendido; `curated/seed_10k.jsonl` es la base histórica del `1.1.0`.
  **Versionado SemVer**: la base es `1.0.0`; cada entrenamiento publicado sube **MINOR**
  (`x.y.0`) si `score_global` mejora ≥5 pts, **PATCH** (`x.y.z`) si la mejora es menor, y
  **MAJOR** solo para cambios incompatibles (`MODEL_VERSION_BUMP=major`). La versión queda en
  `flywheel_meta.json`, `version.json`, la model card y `state/version.json` del dataset.
  Configura tus cuentas y tokens (marcadores `TU_USUARIO`, secretos de Cloudflare/Kaggle/GitHub)
  según `brain-pipeline/README.md`; nada privado se guarda en el repo.
- **Reset a la base 1.0.0 (25/12/2026)**: la versión **`1.1.0` tool-only** (10.000 trayectorias
  sin ejemplos generales; regresión de −16,7 pts en generales y herramientas disparadas por un
  simple «hola») quedó **retirada**. El repo `recargarcod1/Kitsune-0.8B-GGUF` se reseteó a
  la **base limpia `Qwen3.5-0.8B`** (`Kitsune 1.0.0-0.8B`, Q4_K_M + `mmproj`, `version.json`
  1.0.0) y el harness (`local_engine.rs`) recuperó el comportamiento fiel al modelo: se
  eliminaron el fast-path social, el bloqueo de herramientas por saludo, la instrucción
  prioritaria y la reparación permisiva de JSON de tool calls. Datos y evaluación
  reconfigurados: familia `general_chat`, sin `invalid_json`, mínimo 25% general, 136 tareas de
  evaluación (100 código + 36 generales) y seed manual de **15k**.
- **Reentrenamiento 15k completado (26/12/2026) — `1.1.0` corregido publicado**:
  kernel manual con 15.000 ejemplos (10.500 nuevas + 4.500 base; ~30% general),
  LoRA 16-bit, 1 época, máscara de respuestas verificada y GGUF `q4_k_m`
  (`sha256 1b806be117214de44f5396a1d84ed713d4900372932b85b4955f496a5a843b7f`,
  547.314.272 bytes). Evaluación antes/después (136 tareas):
  `score_global` **23,0% → 86,1% (+63,1 pts)**; `coding_score` **1,05% → 88,0%**; `tool_call_rate`, `json_valido_rate`,
  `primer_tool_ok_rate` y `args_ok_rate` **100%**; `think_ok_rate` 100%; `verificación` 20%;
  `general_ok_rate` 88,9% → **80,6%**; `general_sin_tools_rate` **100%** (los saludos ya no
  disparan herramientas). El repo comunitario vuelve a ser el **modelo por defecto** del
  cliente y se auto-actualiza; la base limpia queda como fallback. `3_publicar.py` incorpora
  una puerta de calidad (`EVAL_MIN_DELTA=0.0`, `EVAL_MIN_GENERAL_SIN_TOOLS=0.85`) para no
  publicar futuras regresiones. El flywheel semanal sigue activo (domingos 03:00 UTC,
  ≥1.000 trayectorias nuevas únicas).
- **Envío anónimo desactivado por defecto**: el cliente no manda ninguna trayectoria hasta que
  definas `KITSUNE_FLYWHEEL_ENDPOINT` (y opcionalmente `KITSUNE_FLYWHEEL_TOKEN`, o los incrustas
  al compilar con esas variables de entorno). Por defecto el motor local usa el repo
  comunitario `recargarcod1/Kitsune-0.8B-GGUF` (`1.1.0` corregido);
  `KITSUNE_MODEL_REPO` y `KITSUNE_MODEL_FILE` permiten forzar la base limpia
  (`unsloth/Qwen3.5-0.8B-GGUF`) u otro origen.
- **Subagentes con internet**: Explorer, General y Tester pueden usar `web_search` y
  `web_fetch` (además de las herramientas locales), sin API key (DuckDuckGo/Bing). El
  Explorador tiene 6 pasos y
  General/Tester 8, con más cuota de salida para páginas web y búsqueda web también en el
  modo determinista sin LLM.
- **Entorno**: `KITSUNE_MODEL_REPO`, `KITSUNE_COMMUNITY_MODEL_REPO`, `KITSUNE_MODEL_FILE`,
  `KITSUNE_MODEL_REVISION`, `KITSUNE_MODEL_CHECK_SECS` (auto-actualización cada 6 h por defecto;
  0 = siempre), `HF_TOKEN`, `KITSUNE_FLYWHEEL_ENDPOINT`, `KITSUNE_FLYWHEEL_TOKEN`,
  `KITSUNE_FLYWHEEL_DELAY_SECS`, `KITSUNE_FLYWHEEL_DISABLED=1`.

---

## 3. Arquitectura

```text
crates/kitsune-desktop/
├─ Cargo.toml                  # gpui 0.3, gpui-component 1.1, gpui_platform, tokio, reqwest(stream), ...
└─ src/
   ├─ main.rs                  # gpui_platform::application, init de componentes, ventana Mica/Blurred sin titlebar,
   │                           # Root + AppView, runtime Tokio vivo, auto-corrección de workspace (target/debug|release)
   ├─ app.rs                   # AppView (Render): barra superior glass 38px (≡, ← →, [K] workspace, pestañas de sesión,
   │                           # Inspector, anillo de contexto/coste, controles de ventana), menú ≡ flotante, paleta Ctrl+P,
   │                           # slash commands / (skills y comandos personalizados), panel de contexto, pump
   │                           # async_channel → AppState, menú de modelo, acciones de Ajustes y key_bindings()
   ├─ state.rs                 # AppState + UiMessage + ToolCardView + SessionTab (snapshot por pestaña) +
   │                           # SettingsSection (9 secciones) + proveedores/roles/extensiones/MCP/modelos ocultos +
   │                           # checkpoints + inspector + telemetría + panel de contexto
   ├─ theme.rs                 # Tema "Modern Smoked Glass": lienzo rgba(10,11,14,.86), glass rgba(22,24,31,.68),
   │                           # modal rgba(18,20,27,.84), especular rgba(255,255,255,.14), Fuego #F97316 / Cian #38BDF8
   ├─ session_store.rs         # Sesiones v2 en <state_dir>/sessions.json (mensajes, tools, telemetría, checkpoints;
   │                           # máx. 20 sesiones y 8 checkpoints por sesión, escritura atómica, tolerante a corrupción)
   ├─ preferences_store.rs     # Preferencias en <state_dir>/preferences.json (modelo, proveedores/keys, overrides,
   │                           # límites, extensiones, modelos ocultos, plugins/MCP deshabilitados, UI)
   ├─ custom_commands.rs       # Comandos personalizados `.kitsune/commands/*.md` y `<state_dir>/commands/*.md`
   │                           # (frontmatter `description`, expansión `$ARGUMENTS` / `$1`..`$9`, prioridad proyecto > plugins > global)
   ├─ skills.rs                # Skills Markdown con frontmatter (carga por prioridad, catálogo compacto, lectura/
   │                           # guardado/borrado seguros, sanitizado de slugs)
   ├─ memory.rs                # Memoria persistente Markdown (proyecto/global/usuario), búsqueda y prompt acotado
   ├─ proposals.rs             # Aprendizaje tipo Hermes: propuestas pendientes/procesadas, aprobar/rechazar,
   │                           # detección de secretos y propuestas deterministas al cerrar turnos
   ├─ plugins.rs               # Plugins declarativos `.kitsune/plugins/<dir>/plugin.json` (commands/skills/mcp)
   ├─ folder_picker.rs         # Selector nativo de carpeta (Windows IFileDialog, macOS osascript, Linux zenity/kdialog)
   ├─ diff_util.rs             # Diff de líneas (LCS) para el Inspector: unificado y lado a lado
   ├─ ui/
   │  ├─ fox_logo.rs           # Emblema line-art de trazo fino 1.5px (PathBuilder::stroke + canvas), sin rellenos
   │  ├─ icons.rs              # Iconografía SVG embebida (menú, flechas, git, command, capas, inspector, bot…)
   │  ├─ composer.rs           # Composer glass 740px: acento lateral 2px, ghost controls (+, BUILD/PLAN, modelo,
   │  │                        # Ask/Auto), botón compacto ↑/■ Stop, popovers / (integrados, personalizados, skills),
   │  │                        # @ archivos y selector de modelo con capacidad real/desconocida
   │  ├─ command_palette.rs    # Paleta Ctrl+P + catálogo compartido de comandos / y entradas SlashEntry
   │  ├─ context_panel.rs      # Anillo de contexto de la topbar y panel desplegable con desglose por categorías
   │  ├─ inspector_panel.rs    # Panel derecho estilo Zed (Ctrl+E): pestañas, código numerado, diff unificado/lado a lado
   │  ├─ settings_view.rs      # Vista dedicada Ctrl+, en 2 columnas (210px + 960px): 9 secciones (Preferencias,
   │  │                        # Comportamiento, Apariencia, Proveedores, Modelos, Roles, Extensiones & Skills [MCP+Plugins],
   │  │                        # Memoria y aprendizaje, Atajos)
   │  ├─ message_list.rs       # Lista virtualizada, Kitsune Thought en vivo (<think>/reasoning), filas inline sin borde
   │  │                        # con chevron, código glass y Rewind por turno
   │  ├─ blood_tool_card.rs    # Fila inline sin caja: chevron, estado, tool, preview, duración ms; al expandir,
   │  │                        # tarjeta glass con diff, salida, métricas de ahorro de tokens y Copiar
   │  ├─ telemetry_hud.rs      # HUD inline sin caja: estado, TPS, TTFT, anillo/contexto, ahorro, caché, coste
   │  ├─ sidebar.rs            # Barra lateral opcional 240px (oculta por defecto, Ctrl+B): sesión, workspace, Blood, reglas
   │  └─ workspace_picker.rs   # Bienvenida minimalista: wordmark kits+une (34px), emblema line-art, composer 740px
   │                           # y fila de metadatos (selector de workspace con carpeta nativa, rama Git real, ruta,
   │                           # estado blood ready)
   ├─ blood/
   │  ├─ registry.rs           # ToolSpec + JSON Schema OpenAI/Anthropic (15 tools: Blood, edición, shell,
   │  │                        # spawn_subagent, question, skill, memory, propose_learning)
   │  ├─ runner.rs             # Subprocesos async (bgrep/bfd/bjq/blood/cargo/shell), timeout, cancelación,
   │  │                        # entorno saneado, jail de rutas, streaming stdout/stderr, fallback Rust
   │  └─ compressor.rs         # Compresión por herramienta + artifacts + métricas de tokens
   └─ agent/
      ├─ events.rs             # Command (UI→motor) y AgentEvent (motor→UI): Submit, Cancel, Decide, Compact,
      │                        # NewSession, RestoreSession, SetWorkspace, SetModel, SetMode, SetAgentMode,
      │                        # SetRuntimeConfig, SetProviderKeys, SetSubagentModel, SetExtensions, SetMcpConfig,
      │                        # ReloadWorkspaceContext; ContextBreakdown, telemetría y proveedores
      ├─ models.rs             # Catálogo, resolución de claves/overrides, proveedores activos, precios, TokenUsage
      ├─ discovery.rs          # Descubrimiento dinámico de modelos por proveedor (GET /models, /v1/models)
      ├─ models_dev_cache.rs   # Caché local models.dev (ventana de contexto, razonamiento, visión)
      ├─ mentions.rs           # Extracción/expansión segura de @ruta y @"ruta con espacios" (jail workspace,
      │                        # límites 8 archivos / 12k chars por archivo / 40k totales, valla dinámica)
      ├─ client.rs             # SSE OpenAI-compatible/Anthropic + proveedor guionado de pruebas + retry/backoff
      ├─ context.rs            # System prompt, reglas del workspace, índice de skills, memoria, repo map,
      │                        # desglose de contexto, poda y compactación
      ├─ guard.rs              # LoopGuard (llamadas repetidas, errores, no-progreso) + EvidenceLedger
      ├─ policy.rs             # Hard denies, Ask/Auto-Approve, PLAN solo lectura (plan en .md), allowlist shell,
      │                        # aprobaciones sesión/proyecto
      ├─ roles.rs              # Perfiles de sub-agente (Rápido/Equilibrado/Inteligente) y comportamiento del agente
      ├─ mcp.rs                # Cliente MCP sobre stdio: servidores de `.kitsune/mcp.json` y plugins, tools
      │                        # `mcp__servidor__tool`, estado y refresco
      ├─ mod.rs                # Re-exportaciones del módulo agéntico
      └─ loop_engine.rs        # AgentLoop: streaming, tool calls, aprobaciones, tools paralelas, MCP, skills,
                               # memoria, propuestas, verificación, compactación, telemetría y cierre de turno
```

**Flujo:** `Composer` → `Command` (async_channel) → `AgentLoop` en Tokio → construcción de contexto
cache-safe → `LlmClient` (SSE) → parser incremental de `tool_calls` → `PolicyGate` →
`BloodRunner` (lecturas en paralelo, escrituras/shell secuenciales) → `Compressor` →
`LoopGuard`/`EvidenceLedger` → `AgentEvent` → pump en `cx.spawn` → `AppState` → `cx.notify()`.
La UI nunca bloquea el hilo gráfico.

### Bucle agéntico y ahorro de tokens/coste

- **Prompt cache-safe**: el prefijo estable es `System base → definiciones de tools (orden fijo,
  serialización determinista) → reglas del workspace + repo map (snapshot de sesión)`; después va
  el historial y al final la cola efímera. En Anthropic se envían breakpoints
  `cache_control: {"type":"ephemeral"}` en system, última tool y último mensaje; en
  OpenAI-compatible/NIM/OpenRouter se mantiene el prefijo idéntico byte a byte.
- **Repo map**: al iniciar sesión se ejecuta `blood_map` (Blood `map --json --outline --sig --deps`
  si hay paquete Blood; fallback Rust si no) y se inyecta una sola vez (presupuesto ~7k chars).
- **Compresión**: `compressor.rs` agrupa/limita `bgrep`, extrae errores de `blood check`/`cargo`,
  recorta shell, conserva cabeza/cola y guarda el original en `artifacts/`. La tarjeta muestra
  bytes/tokens y el ahorro; el HUD acumula `Ahorro`.
- **Auto-compactación**: al superar el **75 %** de la ventana del modelo se resume el historial
  antiguo (petición al modelo con el mismo prefijo cacheado; resumen determinista como
  fallback) con plantilla estructurada (Objetivo, Restricciones, Decisiones, Cambios,
  Verificación, Bloqueo/próximo paso, Archivos) y se conservan ~15k tokens recientes (máx. 25 %
  de la ventana) empezando en un mensaje de usuario, sin romper pares `tool_calls`/`tool_result`.
  Si el proveedor rechaza por longitud se compacta y reintenta una vez. Al 60 % se pueden podar
  salidas antiguas de herramientas.
- **LoopGuard**: bloquea la 3.ª llamada idéntica (misma tool + argumentos canónicos), avisa en la
  2.ª; avisa a los 4 errores consecutivos y detiene a los 6; detiene tras 8 pasos sin progreso.
  Límites configurables: `KITSUNE_MAX_STEPS` (def. 24), `KITSUNE_MAX_TURN_COST` (def. 1.50 USD).
- **Autoverificación**: `write_file`/`edit_file` marcan archivos sucios en `EvidenceLedger`;
  tras el lote de herramientas se inyecta un recordatorio para ejecutar `blood_verify` (o
  `exec_shell cargo check/test`). Sin verificación en verde el turno termina como
  `CompletedUnverified` y la UI muestra `⚠ sin verificar`.
- **Resiliencia**: reintentos con backoff ante 408/409/425/429/5xx/red (respeta `Retry-After`);
  cancelación cooperativa (stream + árbol de procesos); errores de tools devueltos al modelo con
  pista de autocorrección; nunca se usa `unwrap()` en rutas de runtime.

---

## 4. Herramientas Blood y permisos

| Tool | Binario / comando | Clase | Notas |
|---|---|---|---|
| `blood_map` | `blood map --json --outline --sig --deps --limit N` | lectura | Fallback: escáner de símbolos Rust. |
| `blood_grep` | `bgrep --json` (ripgrep) | lectura | Fallback: walk + regex Rust. |
| `blood_find` | `bfd --format {} -t f` (fd) | lectura | Fallback: walk + glob Rust. |
| `blood_json` | `bjq -c` (jq) | lectura | Fallback: JSON pointer `.{campo}`. |
| `read_file` | Rust fs | lectura | Rangos de hasta 300 líneas, numeradas. |
| `edit_file` | Rust fs | escritura | Reemplazo exacto único; error con pistas si 0/ambiguo; diff en UI. |
| `write_file` | Rust fs | escritura | Diff antes/después; crea directorios. |
| `exec_shell` | PowerShell / sh | shell | Timeout 1–600 s, salida en vivo, mata árbol con `taskkill /T /F`. |
| `blood_verify` | `blood check/test` o `cargo check/test` | verificación | Auto-detecta Rust/Blood; auto `lang=rust` si hay `Cargo.toml`. |
| `blood_run` | `blood run <file>` | ejecución Blood | Argumentos opcionales. |
| `spawn_subagent` | Rust/Tokio | lectura/subagentes | Hasta 6 tareas en paralelo con rol General, Explorador o Tester. |
| `question` | Rust | lectura | Pregunta al usuario con opciones (2–5) o respuesta libre. |
| `skill` | Rust | lectura | `list` (catálogo) o `load` (cuerpo completo de una skill por nombre). |
| `memory` | Rust | memoria | `list`, `search`, `add`, `forget` sobre memoria de proyecto/global/usuario. |
| `propose_learning` | Rust | propuesta | Crea una propuesta de skill o recuerdo para aprobar en Ajustes. |
| `mcp__servidor__tool` | stdio MCP | externa | Herramientas de servidores MCP habilitados (preguntan en Ask, bloqueadas en PLAN). |

**Política (determinista, `agent/policy.rs`):**
- **Hard denies inmutables**: escritura en `.git/**` o `.kitsune/**`; comandos destructivos
  (`rm -rf /|~|.`, `Remove-Item -Recurse -Force C:\`, `format`, `bcdedit`, `iex`, `git push --force`,
  `git clean -fdx`, `curl|iex`, etc.). Toda ruta se resuelve y canonicaliza dentro del workspace.
- **Ask** (defecto): lecturas y búsquedas Blood se permiten; `edit_file`, `write_file`,
  `exec_shell`, `blood_verify`, `blood_run` y las tools MCP piden aprobación. Lectura de `.env*`,
  claves o `secrets/` pide aprobación explícita (`.env.example` está permitido).
- **Auto-Approve**: aprueba sin preguntar todas las tools permitidas (lecturas, ediciones dentro
  del workspace, shell, Blood, MCP…); solo se detiene ante los **hard-deny** inmutables.
- **PLAN (solo lectura)**: bloquea edición, shell y herramientas con efectos; únicamente permite
  guardar el plan en un archivo Markdown seguro (`.md` dentro del workspace, fuera de `.git`,
  `.kitsune`, `secrets/` y `.env*`). En PLAN solo se permite el rol `explorer` de sub-agentes.
- Aprobaciones: **Una vez / Sesión / Proyecto / Rechazar**. Las de proyecto se guardan en
  `.kitsune/permissions.json` como claves permitidas y nunca levantan un hard deny.

Subprocesos: entorno saneado (se eliminan `*_API_KEY`, `*TOKEN*`, `*SECRET*`, `*PASSWORD*`),
timeout, cancelación con muerte del árbol, captura limitada (512 KiB, salida completa en artifact),
y resolución de binarios Blood: `KITSUNE_BLOOD_TOOLS` → `resources/blood-tools/<triple>` del
workspace → `target/blood-tools` → directorios del ejecutable → `PATH`; compilador Blood:
`KITSUNE_BLOOD_BIN` → `.cache/blood-*/bin/blood*` (workspace y ancestros del ejecutable) → `PATH`.

---

## 5. Interfaz GPUI (OpenCode Desktop + Modern Smoked Glass)

- **Ventana y cristal ahumado real**: `WindowBackgroundAppearance::MicaBackdrop` en Windows 11
  (`Blurred` en otras plataformas), `titlebar: None` y barra superior glass propia de `38px`.
  Lienzo de lectura `rgba(10, 11, 14, 0.86)`, superficies glass `rgba(22, 24, 31, 0.68)` con borde
  `1px rgba(255, 255, 255, 0.08)` y reflejo especular superior `rgba(255, 255, 255, 0.14)`;
  modales `rgba(18, 20, 27, 0.84)` con sombra profunda. Acento Fuego `#F97316` en BUILD y Cian
  `#38BDF8` en PLAN; tipografía principal `#F2F3F5`, secundaria `#8A8F9E`, apagada `#4E5361`.
- **Barra superior unificada**: botón `≡` (menú glass flotante con Nueva sesión `Ctrl+T`, Paleta de
  comandos `Ctrl+P`, Inspector de archivos `Ctrl+E`, Ajustes `Ctrl+,` y Salir), navegación `←` `→`
  entre pestañas, badge `[K] Workspace` (zona de arrastre), **pestañas de sesión** (título tomado
  del primer prompt, máx. 28 chars + `…`; `+`, cerrar `×`; `Ctrl+W` cierra la pestaña activa y
  `Ctrl+Tab`/`Ctrl+Shift+Tab` navegan entre pestañas), botón ghost `Inspector`, **anillo de
  contexto** + coste compacto (`ctx 2% · $0.0000`) y controles de ventana `— ▢ ✕`. Al pulsar el
  anillo se despliega el **panel de contexto** con el desglose por categorías (archivos,
  subagentes, pensamiento, shell, imágenes, mensajes, catálogo de tools, reglas, skills,
  memoria, sistema, repo map y MCP); con ventana desconocida se muestran tokens absolutos sin
  porcentaje. Cada pestaña guarda un snapshot de mensajes, tarjetas de tools, telemetría, turnos,
  checkpoints e Inspector; al cambiarla se reinyecta su historial al motor con `RestoreSession`
  (re-expandiendo sus menciones `@` y recargando reglas/skills/memoria).
- **Sin barra lateral fija**: el lienzo queda despejado; la sidebar de 240px es opcional y se activa
  desde Ajustes → Apariencia o con `Ctrl+B`.
- **Bienvenida sin chat activo**: la app arranca **sin pestañas** (o con sesiones persistidas
  cargadas como pestañas inactivas) y muestra la ventana de bienvenida siempre que no hay
  conversación activa. Incluye el emblema line-art de trazo fino `1.5px` + wordmark `kitsune` de
  34px (`kits` `#5A5F6E`, `une` `#F2F3F5`), Composer Glass centrado de `740px` y fila de metadatos
  debajo: selector `Workspace ▾` (abre un editor con campo de ruta, `Elegir carpeta…` con diálogo
  nativo del sistema, `Abrir` y `Usar cwd`; `Enter` aplica), rama Git real
  (`git rev-parse --abbrev-ref HEAD`), ruta completa y estado
  `blood ready` / `blood · fallback Rust`. Si existe, muestra el aviso más reciente (`Notice`).
  El primer prompt crea la pestaña y la titula recortando la primera línea no vacía a 28 chars.
- **Nueva sesión, cierre y pestañas**: `Ctrl+T` / `Ctrl+N` / botón `+` con una conversación activa
  guardan su snapshot y abren una pestaña nueva en blanco (que muestra la bienvenida hasta el
  primer prompt); sin conversación activa permanecen en la bienvenida sin acumular pestañas vacías
  ni mostrar el aviso redundante «Nueva sesión: nueva sesión». Cerrar la última pestaña (`×` o
  `Ctrl+W`) la elimina y vuelve a la bienvenida sin crear pestañas «Sesión N» en bucle.
- **Persistencia de sesiones (v2)**: las pestañas con conversación se guardan en
  `<state_dir>/sessions.json` (`%USERPROFILE%\.kitsune`, `$HOME/.kitsune` o `KITSUNE_HOME`) tras finalizar un turno,
  resetear la sesión o abrir/cambiar/cerrar pestañas; hasta 20 sesiones con mensajes, tarjetas
  de tools, razonamiento, telemetría, checkpoints (máx. 8 por sesión) e Inspector, escritura
  atómica y tolerante a archivos ausentes o corruptos (lee también el formato v1). Al arrancar
  se cargan como pestañas inactivas y la bienvenida sigue visible hasta abrir una o enviar un
  prompt. Las **preferencias** (modelo activo, proveedores/keys, overrides, límites,
  extensiones, modelos ocultos, plugins/MCP deshabilitados y UI) se guardan en
  `<state_dir>/preferences.json` con escritura atómica y permisos restringidos.
- **Composer Glass**: `Textarea` multilínea (`Enter` envía, `Shift+Enter` nueva línea), acento
  lateral de `2px` según modo, controles internos fantasma (`+` inserta `@`, `BUILD/PLAN · Ask · Tab`,
  modelo activo con indicador de credencial, `Ask/Auto-Approve`), botón glass compacto de `28px`
  (`↑` enviar / `■` detener) y compactación rápida. Popovers glass para modelo, menciones `@`
  (`bfd`, hasta 8 sugerencias visibles de 24) y comandos `/`.
- **Menciones `@` y contexto adjunto**: al escribir `@` al inicio o tras un espacio al final del
  composer se abre el popover de archivos del workspace (búsqueda con `bfd`, fallback Rust), con
  `↑`/`↓` para navegar y `Enter`/`Tab` o clic para insertar `@ruta `. Al enviar, `mentions.rs`
  expande las menciones `@ruta` o `@"ruta con espacios"` del prompt y adjunta el contenido de los
  archivos al mensaje del modelo:
  - **Sintaxis y extracción**: `@ruta/relativa` o `@"ruta con espacios"`; ignora correos
    (`a@b`) y tokens vacíos, recorta puntuación final pegada y deduplica. La burbuja del usuario
    conserva el texto original.
  - **Jail de workspace**: rechaza rutas vacías, absolutas, con prefijo de unidad o `..`;
    canonicaliza el archivo real y exige que siga dentro de la raíz del workspace.
  - **Filtros y límites**: como máximo **8 archivos** por mensaje, **12 000 chars por archivo**
    (truncado con aviso para usar `read_file`) y **40 000 chars totales**; ignora archivos
    inexistentes, vacíos, binarios (NUL en los primeros 2 KiB) o mayores de 512 000 bytes.
  - **Formato**: añade al prompt original un bloque `# Contexto adjunto (menciones @)` con un
    apartado `## @ruta` por archivo, valla de código dinámica (más larga que cualquier racha de
    backticks del contenido) y etiqueta de lenguaje por extensión. Sin menciones válidas el
    prompt queda intacto.
  - **Aviso en timeline**: `Contexto @ adjuntado (N): archivo1, archivo2 · ~T tokens.` (los
    tokens se estiman localmente). Al restaurar una pestaña también se re-expanden las menciones
    de su historial contra el workspace actual.
- **Paleta de comandos `Ctrl+P`**: modal glass centrado con búsqueda instantánea y navegación
  `↑`/`↓`/`Enter`/`Esc`; acciones reales: Nueva sesión (`Ctrl+T`), Alternar PLAN/BUILD (`Tab`),
  Cambiar modelo, Compactar contexto (`Ctrl+O`), Ejecutar verificación Blood (`blood_verify`),
  Mapear repositorio (`blood_map`), Abrir Inspector (`Ctrl+E`) y Abrir Ajustes (`Ctrl+,`).
- **Comandos `/`**: al escribir `/` al inicio del composer (sin espacios ni saltos) se despliega el
  menú filtrado en vivo con: los comandos integrados de la paleta, **`/skills`** (lista las skills
  disponibles sin enviar nada al motor), **`/skill <nombre> [extra]`** (expande el cuerpo de la
  skill como prompt), los **comandos personalizados** de `.kitsune/commands/*.md` (y
  `<state_dir>/commands/*.md`) con `$ARGUMENTS`/`$1`..`$9`, y los comandos aportados por **plugins**
  habilitados. `↑`/`↓` navegan, `Enter`/`Tab` o clic ejecutan la acción seleccionada.
- **Chat como línea de tiempo**: mensajes del usuario en burbuja glass sutil (`rgba(255,255,255,0.05)`),
  respuestas del asistente directamente sobre el lienzo; `Kitsune Thought` y cada tool Blood se
  renderizan como filas inline sin borde con chevron y duración; al hacer clic se despliega una
  tarjeta glass con razonamiento, diff, salida y `Copiar`. El HUD de telemetría (TPS, TTFT,
  contexto, ahorro, caché, coste de sesión/turno) es una línea discreta sin caja.
- **Inspector derecho estilo Zed** (`Ctrl+E`): pestañas de archivos, código numerado, diff
  unificado o lado a lado y checkpoints con `Restaurar checkpoint (N)`.
- **Vista dedicada de Ajustes** (`Ctrl+,`, se cierra con `Ctrl+,` o «Volver a la aplicación»):
  dos columnas (`210px` + `960px`) con búsqueda y **9 secciones**: **Preferencias** (workspace
  activo con `Elegir carpeta…`/`Usar cwd`/`Nueva sesión`, PLAN/BUILD, Ask/Auto-Approve, pasos
  máx. 2–64, coste máx. por turno con `0 = sin límite`, auto-compactación 30–95 % por defecto
  75 %, `Guardar y aplicar` en caliente y `Restablecer límites`), **Comportamiento**
  (Equilibrado / Directo / Exhaustivo / Proactivo), **Apariencia** (barra lateral opcional,
  Inspector derecho, tema Modern Smoked Glass y material de ventana), **Proveedores**
  (`+ Conectar` para NVIDIA NIM, OpenAI, Anthropic, OpenRouter, OpenCode Zen, OpenCode Go,
  Groq, DeepSeek, Mistral, xAI, Together AI, Fireworks y Endpoint propio; API key y Base URL por
  proveedor, conexión efectiva por entorno o sesión con key enmascarada, `Descubrir modelos`,
  `Desconectar`, `Guardar conexión`, más override global equivalente a
  `KITSUNE_API_KEY`/`KITSUNE_BASE_URL`), **Modelos** (solo proveedores con API activa, agrupado
  por API/proveedor, con ventana/capacidad real o «capacidad desconocida», precio, estado
  `KEY ✓`/`OCULTO` y botón `Ocultar`/`Mostrar`; `Actualizar modelos`; clic para seleccionar),
  **Roles (Sub-agentes)** (perfil automático Rápido / Equilibrado / Inteligente o modelo
  explícito), **Extensiones & Skills** (interruptores de reglas, skills y herramientas Blood,
  archivos detectados, **servidores MCP** con estado/herramientas y recarga, y **plugins**
  declarativos con sus contadores y errores), **Memoria y aprendizaje** (propuestas pendientes
  con Aprobar/Rechazar, recuerdos persistentes con Borrar y skills instaladas con apertura y
  borrado) y **Atajos**. Las credenciales se guardan en `preferences.json` (con permisos
  restringidos) y las variables de entorno siguen siendo el respaldo.
- **Motor conectado a los ajustes**: `SetProviderKeys` resuelve credenciales por proveedor,
  `SetModels` sincroniza el catálogo descubierto (el motor elige sub-agentes entre los modelos
  con credenciales), `SetSubagentModel`/`SetSubagentProfile` fijan el rol explorador,
  `SetAgentBehavior` inyecta el estilo de trabajo, `SetExtensions` recarga reglas/skills y
  filtra las herramientas enviadas al modelo y ejecutables por el bucle.

### Atajos de teclado

Bindings globales registrados en `key_bindings()` (`app.rs`) y contexto del composer/paleta:

| Atajo | Contexto | Acción |
|---|---|---|
| `Ctrl+P` | Global | Abrir/cerrar la paleta de comandos (escribir filtra; `↑`/`↓` navegan; `Enter` ejecuta; `Esc` cierra). |
| `Ctrl+T` / `Ctrl+N` | Global | Nueva sesión: con conversación activa abre pestaña nueva en blanco; sin conversación permanece en bienvenida. |
| `Ctrl+W` | Global | Cerrar la pestaña activa; si es la última, volver a la bienvenida. |
| `Ctrl+Tab` / `Ctrl+Shift+Tab` | Global | Siguiente / anterior pestaña (si no hay activa, abre la primera/última persistida). |
| `Ctrl+E` | Global | Mostrar/ocultar el Inspector derecho. |
| `Ctrl+,` | Global | Abrir/cerrar la vista de Ajustes. |
| `Ctrl+B` | Global | Mostrar/ocultar la barra lateral opcional. |
| `Ctrl+O` | Global | Compactar el contexto manualmente. |
| `Esc` | Global / composer | Cerrar paleta, menú `≡`, popovers `/`, `@`, modelo o detener el turno en curso; si no, pasa el `Esc` al input. |
| `Ctrl+.` | Global | Detener el turno en curso (o cerrar paleta/menú si están abiertos). |
| `Tab` | Composer | Aceptar la sugerencia activa de `/` o `@`; con input vacío alterna PLAN/BUILD; con texto inserta indentación. |
| `Enter` | Composer / paleta | Aceptar la sugerencia activa de `/`/`@` (o ejecutar en paleta); si no, enviar el mensaje. |
| `Shift+Enter` | Composer | Nueva línea sin enviar. |
| `↑` / `↓` | Composer | Navegar sugerencias de menciones `@`, comandos `/` y paleta abierta; si no hay ninguna, mover el cursor. |
| `/` | Composer (inicio) | Abrir el autocompletado de comandos compartido con la paleta. |
| `@` | Composer (inicio o tras espacio) | Abrir el buscador de archivos del workspace (`bfd`); el botón `+` inserta `@`. |

> La sección Ajustes → Atajos lista 16 atajos e incluye también `Ctrl+W`, `Ctrl+Tab` y
> `Ctrl+Shift+Tab`.

---

## 6. Pruebas y verificación

- Suite local (`cargo test -p kitsune-desktop`): **más de 390 tests** sin red — descubrimiento de
  modelos por proveedor (parsing OpenAI/OpenRouter/Anthropic/models.dev, filtros de chat/gratis,
  endpoints OpenCode Zen/Go), perfiles de sub-agente (Rápido/Equilibrado/Inteligente),
  comportamiento del agente, compresión y artifacts, registry, parser SSE/Anthropic (UTF-8/CRLF
  partidos entre chunks, JSON truncado, usage parcial, `cache_control` con tools filtradas,
  timeouts y cancelación), bucle completo con proveedor guionado interno, flujo de aprobación en
  modo Ask con `blood_verify`, matriz de permisos (Auto-Approve, hard-deny y PLAN solo lectura
  con plan en `.md`), LoopGuard, compactación sin romper pares tool, modelos y overrides de
  Ajustes, diff LCS, checkpoints, etiquetas `<think>`, sub-agentes deterministas, umbral de
  compactación configurable, auto-corrección de workspace, menciones `@`, iconos SVG y formato
  UI, paleta `Ctrl+P` y comandos `/`, historial y snapshot de pestañas, bienvenida y cierre de la
  última pestaña, persistencia de sesiones v2 y preferencias (`preferences.json`), skills
  (frontmatter, carga por prioridad, guardado/borrado, catálogo), memoria persistente
  (dedupe, búsqueda, rutas seguras), propuestas de aprendizaje (aprobar/rechazar, detección de
  secretos), comandos personalizados, plugins declarativos (rutas seguras, autodetección),
  cliente MCP, credenciales por proveedor enmascaradas, modelos ocultos y detección de la rama
  Git real.
- Prueba en vivo (`cargo test -p kitsune-desktop live_nvidia -- --ignored --nocapture`):
  requiere `NVIDIA_API_KEY`; crea un workspace temporal con `Cargo.toml`, pide al modelo
  (`nvidia/nemotron-3.5-lightning-30b-a3b`) leer `nota.txt`, escribir `copia.txt` en mayúsculas,
  ejecutar `blood_verify` (cargo check) y responder; valida archivos, tools, streaming de
  razonamiento, tokens/caché, TTFT/TPS y estado `Completed` verificado.
- La GUI se validó manualmente contra NVIDIA NIM (`--auto-approve`): lectura, escritura,
  verificación Rust en verde, tarjetas de tools, razonamiento plegable y HUD en vivo.

---

## 7. Limitaciones conocidas y notas

- `blood map` puede tardar ~10 s por invocación en este repositorio (comportamiento del CLI Blood
  0.0.22 con su store); en workspaces sin paquete Blood se usa el fallback Rust instantáneo.
- NIM/OpenRouter Auto no tienen precio público en la tabla: el HUD muestra `$0.0000`; configura
  `KITSUNE_PRICE_INPUT`/`KITSUNE_PRICE_OUTPUT` con un modelo propio si necesitas estimación.
- El coste de tokens se basa en el `usage` reportado por el proveedor; si no llega, se estima
  localmente y se marca como estimado.
- Los modelos cuya ventana de contexto no publica ni el proveedor ni `models_dev_cache` muestran
  «capacidad desconocida» y tokens absolutos en el anillo/panel de contexto (sin porcentaje).
- Los modelos ocultos en Ajustes → Modelos siguen disponibles para el motor si son el modelo
  activo, pero no aparecen en el selector del composer ni en Roles.
- `kitsune-core`/`kitsune-cli` siguen siendo el backend de la CLI; la GUI GPUI es independiente.

## Licencia

- Código propio de Kitsune: **GNU GPLv3** (`LICENSE`).
- GPUI (Apache-2.0), gpui-component / GPUI Kit (Apache-2.0) y binarios Blood (MIT, ver
  `resources/blood-tools/LICENSE` y `THIRD_PARTY_NOTICES.md`).
