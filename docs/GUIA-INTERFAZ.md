# Guía de interfaz, sesiones, menciones `@` y atajos — Kitsune

Documento complementario de `README.md` para la app de escritorio **GPUI**
(`crates/kitsune-desktop`, binario `kitsune-gui`). Todo lo descrito corresponde al
código de `app.rs`, `state.rs`, `agent/mentions.rs`, `session_store.rs` y `ui/`.

---

## 0. Layout de directorios

| Ruta | Contenido |
|---|---|
| `%USERPROFILE%\.kitsune` (`$HOME/.kitsune` en Unix, o `KITSUNE_HOME`) | Datos globales de la app: `preferences.json`, `sessions.json`, `skills/`, `commands/`, `memory/`, `proposals/`, `artifacts/`, `blood-store/`, `models_cache.json`, `providers.json`, `checkpoints.json`, `kitsune.db`, `shims/` y `permissions-audit.jsonl`. |
| `<workspace>\.kitsune` | Configuración del proyecto: `rules/` y reglas (`AGENTS.md`, `KITSUNE.md`…), `skills/`, `commands/`, `memory/`, `mcp.json`, `permissions.json` y `plugins/`. |
| `%USERPROFILE%\Kitsune` | Workspace por defecto (carpeta visible; se crea al arrancar si falta). Se restaura el último workspace elegido si sigue siendo válido. |
| `%LOCALAPPDATA%\Programs\Kitsune` | Directorio de instalación; nunca se usa como workspace automático. |

`KITSUNE_HOME` sobreescribe por completo el directorio global de datos (sin migraciones). Si
`%USERPROFILE%\.kitsune` no existe, se migra el primer legado disponible en orden:
`%APPDATA%\Kitsune`, `%APPDATA%\KitsuneV2`, `%LOCALAPPDATA%\Kitsune`. En el resto del documento,
`<state_dir>` se refiere al directorio global de datos.

---

## 1. Bienvenida y sesiones

### Arranque sin chat activo
- La app arranca con la lista de pestañas vacía y muestra la **ventana de bienvenida**
  mientras no haya conversación visible (`AppState::has_conversation()`).
- La bienvenida contiene:
  - Emblema *line-art* (`ui/fox_logo.rs`, trazo de 1.5 px) y wordmark `kitsune` de 34 px
    (`kits` en `#5A5F6E`, `une` en `#F2F3F5`).
  - Composer Glass centrado de 740 px (`ui/composer.rs`).
  - Fila de metadatos: selector de workspace (`Workspace ▾`), rama Git real
    (`git rev-parse --abbrev-ref HEAD`), ruta completa y estado `blood ready` o
    `blood · fallback Rust`.
  - Si existe un aviso reciente (`UiMessage::Notice`), se muestra debajo.
- El selector de workspace abre un editor con campo de ruta, botón `Elegir carpeta…`
  (selector nativo del sistema vía `folder_picker.rs`: IFileDialog en Windows,
  `osascript` en macOS, `zenity`/`kdialog` en Linux), botón `Abrir`, `Usar cwd` y `Enter`
  para aplicar. La misma acción está disponible en Ajustes → Preferencias.
- El primer mensaje crea la pestaña activa (`ensure_active_tab`) y la titula.

### Pestañas de sesión
- **Título**: se toma del primer prompt del usuario: primera línea no vacía, espacios
  colapsados a uno, máximo **28 caracteres** y `…` si se recorta. Si el prompt queda
  vacío, el título es `Nueva sesión`.
- **Snapshot por pestaña**: cada `SessionTab` conserva `title`, `messages`, `telemetry`,
  `turns`, `last_iterations`, `last_stop`, `last_error`, `checkpoints`,
  `inspector_tabs` e `inspector_active`.
- **Cambiar de pestaña**: guarda el snapshot de la activa, carga el de la destino y envía
  `Command::RestoreSession { history, session_cost_usd, compression_saved_tokens, prune_saved_tokens }`
  al motor con los pares `(user, assistant)` y la telemetría acumulada de la pestaña.
  El motor reinicia su contexto, reinyecta el historial (re-expandiendo las menciones
  `@` de cada mensaje de usuario contra el workspace actual) y recarga reglas/skills,
  sin insertar avisos en la conversación.
- **Nueva sesión** (`Ctrl+T`, `Ctrl+N`, botón `+` de la barra superior):
  - Con una conversación activa: guarda su snapshot y abre una pestaña nueva vacía
    (se muestra la bienvenida hasta enviar el primer prompt).
  - Sin conversación activa (o sin pestaña activa): limpia el estado visible y permanece
    en la bienvenida **sin acumular pestañas vacías** ni emitir el aviso redundante
    «Nueva sesión: nueva sesión».
- **Cerrar pestaña** (`×` o `Ctrl+W`):
  - Si hay más de una, elimina la pestaña; si era la activa, carga la siguiente/adyacente
    y restaura su historial en el motor.
  - Si era la última, elimina la lista de pestañas, resetea el estado visible, envía
    `Command::NewSession` y vuelve a la bienvenida (no se crean pestañas «Sesión N» en
    bucle).
- Mientras hay un turno en curso (`busy`), abrir/cambiar/cerrar pestañas está bloqueado;
  `Ctrl+T`/`Ctrl+N` avisa que se detenga el turno con `Esc`.

### Persistencia de sesiones (`session_store.rs`, formato v2)
- Archivo: `<state_dir>/sessions.json`, donde `<state_dir>` es `KITSUNE_HOME` o
  `%USERPROFILE%\.kitsune` (`$HOME/.kitsune` en Unix; con fallback temporal).
- Formato versionado (`version: 2`): cada sesión conserva título, mensajes (incluidas
  tarjetas de tools, razonamiento y avisos), telemetría acumulada y checkpoints (máximo
  8 por sesión). El formato v1 (`title` + `history`) se sigue leyendo y se migra.
- Se guardan solo pestañas con historial, como máximo **20**.
- Escritura atómica (`*.json.tmp` + `rename`, con fallback de escritura directa).
- Al arrancar, las sesiones guardadas se cargan como **pestañas inactivas**: la
  bienvenida sigue visible hasta que el usuario abra una pestaña o envíe un prompt.
- Archivo ausente o corrupto: se ignora y la app arranca limpia en la bienvenida.
- **Nunca se guardan API keys** en `sessions.json`.
- Se persiste al terminar un turno (`TurnFinished`), al cambiar de workspace
  (`WorkspaceChanged`, que archiva las pestañas del workspace anterior) y al abrir,
  cambiar o cerrar pestañas. `Command::NewSession` no emite eventos de reset: la UI ya
  limpió su estado antes de enviarlo.
- **Compactación manual** (`Ctrl+O`): si no hay conversación activa se avisa sin enviar
  el comando; si la hay, la UI queda ocupada hasta `AgentEvent::CompactionDone` (el motor
  emite un aviso si aún no hay historial suficiente).

### Persistencia de preferencias (`preferences_store.rs`)
- Archivo: `<state_dir>/preferences.json` (`%USERPROFILE%\.kitsune\preferences.json`, o
  `KITSUNE_HOME`; escritura atómica y permisos restringidos al
  usuario actual, best-effort con `icacls` en Windows).
- Guarda el modelo activo, proveedores con sus API keys y Base URL, overrides globales,
  rol de sub-agentes, comportamiento, límites (pasos, coste, auto-compactación),
  extensiones (reglas, skills, herramientas deshabilitadas), **modelos ocultos**,
  servidores MCP y plugins deshabilitados, modo Ask/Auto-Approve, modo PLAN/BUILD y
  preferencia de barra lateral. Nunca persiste el estado transitorio `thinking`.

### Anillo y panel de contexto (`ui/context_panel.rs`)
- La barra superior muestra un **anillo de contexto** junto al coste. Si el modelo publica
  su ventana, el anillo y el porcentaje reflejan el uso real; si la ventana es
  desconocida (`0`), se muestran tokens absolutos sin porcentaje inventado.
- Al pulsar el anillo se despliega el **panel de contexto** con la barra proporcional y
  el desglose por categorías: archivos, subagentes, pensamiento, shell, imágenes,
  mensajes, catálogo de herramientas, reglas (`AGENTS.md`), sistema, skills, memoria,
  repo map y MCP. `Esc` o un clic fuera lo cierran.

---

## 2. Menciones `@` y contexto adjunto

Implementación: `crates/kitsune-desktop/src/agent/mentions.rs`, invocada por
`run_turn` antes de añadir el mensaje del usuario al contexto y por `RestoreSession`.

### En el composer
- Al escribir `@` al inicio del texto o precedido por un espacio, y siempre que sea la
  última palabra sin espacios (`trailing_mention` en `app.rs`), se abre el popover
  glass de menciones.
- La búsqueda usa `quick_find_files` (`bfd --format {} -t f --max-results`, con
  fallback Rust si `bfd` no está disponible), con hasta 24 resultados; el popover
  muestra como máximo 8 y el resto como `… y N archivo(s) más`.
- Navegación: `↑`/`↓` cambian la selección; `Enter` o `Tab` o clic insertan `@ruta `
  sustituyendo la consulta; `Esc` cierra sin insertar.
- El botón `+` del composer añade `@` al final del texto (con espacio previo si hace
  falta).
- Estados visibles: `Buscando con bfd…` mientras carga y `Sin coincidencias en el
  workspace` si no hay resultados.
- Las sugerencias solo cubren el caso sin espacios; para rutas con espacios debe
  escribirse manualmente `@"ruta con espacios"`.

### Extracción
- Sintaxis aceptada: `@ruta/relativa` o `@"ruta con espacios"`.
- Se reconoce `@` al inicio del texto o tras espacio, `(`, `[`, `{`, `"`, `'` o
  backtick; por eso se ignoran correos como `foo@bar.com`.
- Se recorta puntuación final pegada (`, ; : ! ? ) ] } .`) y se elimina duplicados.
- Si no hay menciones válidas, el prompt del modelo queda idéntico al texto escrito.

### Jail y filtros de seguridad
- La ruta debe ser **relativa**: se rechazan vacías, absolutas, con prefijo de unidad
  (`:`), `..` o rutas inválidas; se normalizan `./` y separadores `\` → `/`.
- Se canonicaliza el archivo real y se exige que comience dentro de la raíz
  canonicalizada del workspace (protege contra enlaces simbólicos que escapen).
- Se ignora el archivo si:
  - no existe, no es archivo regular, está vacío o supera **512 000 bytes**;
  - es binario (byte NUL en los primeros 2048 bytes);
  - su contenido está vacío o solo tiene espacios; la lectura de texto usa UTF-8
    tolerante (`from_utf8_lossy`).

### Límites y formato
- Máximo **8 archivos** por mensaje.
- Máximo **12 000 caracteres por archivo**; si se excede, se recorta y se añade:
  `_(archivo truncado a N caracteres de M; usa read_file para ver el resto)_`.
- Máximo **40 000 caracteres totales**; el presupuesto de cada archivo es el mínimo
  entre 12 000 y el restante total, y el proceso se detiene si quedan menos de 200.
- Al prompt original se añade:

  `````markdown
  ---
  # Contexto adjunto (menciones @)
  Archivos referenciados por el usuario con @ (N); úsalos como contexto fiable sin releerlos salvo que necesites más detalle.

  ## @ruta/al/archivo.rs
  ````rust
  …contenido…
  ````
  `````

- La valla de código es dinámica: longitud `max(racha_más_larga_de_backticks, 2) + 1`,
  por lo que como mínimo son 3 backticks y nunca colisiona con el contenido.
- Se añade etiqueta de lenguaje según la extensión (`rust`, `typescript`, `javascript`,
  `python`, `json`, `toml`, `markdown`, `html`, `css`, `bash`, `sql`, `c`, `cpp`,
  `csharp`, `go`, `java`, `kotlin`, `ruby`, `php`, `swift`, `xml`; vacía si no se conoce).
- `MentionExpansion.context_tokens` estima los tokens del bloque adjunto con
  `estimate_tokens` para mostrarlos en el aviso.

### Qué ve el usuario y qué recibe el modelo
- La burbuja del usuario en la timeline conserva el texto original con `@ruta`.
- El modelo recibe el prompt original seguido del bloque `# Contexto adjunto (menciones @)`.
- Al iniciar el turno se emite un `AgentEvent::Notice` visible en la timeline:
  `Contexto @ adjuntado (N): archivo1, archivo2 · ~T tokens.`
- Al cambiar/restaurar una pestaña (`RestoreSession`), cada mensaje de usuario del
  historial se re-expande contra el workspace actual antes de reinyectarlo.

---

## 3. Paleta `Ctrl+P` y comandos `/`

La paleta modal y el autocompletado `/` comparten el catálogo `PaletteCommand::ALL`
(`ui/command_palette.rs`):

| Comando | Pista | Acción real |
|---|---|---|
| Nueva sesión | `Ctrl+T` | Abre pestaña nueva o permanece en bienvenida según haya conversación. |
| Alternar modo PLAN / BUILD | `Tab` | Cambia el modo agente activo. |
| Cambiar modelo | `Modelo` | Abre el selector de modelo del composer. |
| Compactar contexto | `Ctrl+O` | Envía `Command::Compact`. |
| Ejecutar verificación Blood | `blood_verify` | Envía un prompt al motor pidiendo ejecutar `blood_verify` y explicar el resultado. |
| Mapear repositorio | `blood_map` | Envía un prompt pidiendo mapear la arquitectura con `blood_map`. |
| Abrir Inspector | `Ctrl+E` | Alterna el panel Inspector derecho. |
| Abrir Ajustes | `Ctrl+,` | Abre la vista de Ajustes. |

- **Paleta `Ctrl+P`**: búsqueda instantánea por etiqueta, palabras clave y pista;
  `↑`/`↓` recorren resultados, `Enter` ejecuta, `Esc` cierra. Si no hay coincidencias
  muestra un texto de ayuda.
- **Comandos `/`**: se activan cuando el composer empieza por `/` sin espacios ni
  saltos de línea; filtran en vivo con la misma consulta. `Enter`/`Tab` o clic ejecutan
  la entrada seleccionada. El menú `/` (`filtered_slash_entries`) combina, en este orden:
  1. **Integrados**: los 8 comandos de la paleta anteriores.
  2. **Personalizados** de `.kitsune/commands/*.md`, `<state_dir>/commands/*.md` (globales)
     y de plugins habilitados. Se invocan como `/nombre argumentos`, sustituyen
     `$ARGUMENTS` (o `${ARGUMENTS}`) y `$1`..`$9`, y admiten frontmatter `description:`.
     Prioridad ante colisión: proyecto > plugins (alfabético) > global.
  3. **Skills** (`Sparkles`): `/skill <nombre>` rellena el composer para invocar la skill;
     `/skills` (o `/skill list`) lista las skills disponibles en un aviso sin enviar nada
     al motor. Al enviar `/skill <nombre> [extra]`, la app expande el cuerpo de la skill
     como prompt para esa petición; si no existe, avisa con las disponibles.
- Las skills bloqueantes (sin nombre/descripción válidos o con frontmatter sin cerrar) se
  omiten del menú `/`.

---

## 4. Ajustes (`Ctrl+,`)

Vista dedicada de dos columnas (`210px` de navegación + contenido máximo `960px`),
búsqueda que filtra secciones por etiqueta/palabras clave/atajos, y botón «Volver a la
aplicación». Secciones:

- **Preferencias**: workspace activo (`Elegir carpeta…` con selector nativo, `Usar cwd`,
  `Nueva sesión`), recuento de reglas/skills detectadas y activas, modo PLAN/BUILD,
  autonomía Ask/Auto-Approve (Auto-Approve no pregunta salvo hard-deny; PLAN es solo
  lectura y solo permite guardar el plan en un `.md` seguro), pasos máximos por turno
  (`2–64`), coste máximo por turno (`0 = sin límite`), auto-compactación (`30–95 %`, por
  defecto `75 %`), `Guardar y aplicar` en caliente y `Restablecer límites`.
- **Comportamiento**: estilo de trabajo del agente — **Equilibrado**, **Directo**,
  **Exhaustivo** o **Proactivo** — con descripción; se inyecta en el prompt de sistema
  (`SetAgentBehavior`) y se aplica en el siguiente turno sin cambiar permisos ni PLAN/BUILD.
- **Apariencia**: barra lateral opcional, Inspector derecho, tema Modern Smoked Glass
  y material de ventana (`MicaBackdrop + Blurred`).
- **Proveedores**: presets `+ Conectar` para NVIDIA NIM, OpenAI, Anthropic, OpenRouter,
  **OpenCode Zen** (pago por uso, `OPENCODE_API_KEY`, base
  `https://opencode.ai/inference/openai/v1`), **OpenCode Go** (suscripción, comparte
  `OPENCODE_API_KEY`, base `https://opencode.ai/inference/go/openai/v1`), Groq, DeepSeek,
  Mistral, xAI, Together AI, Fireworks y Endpoint propio; por proveedor se edita API key
  y Base URL opcional, con `Guardar conexión`, `Descubrir modelos` y `Desconectar`. Debajo
  se muestra el estado del descubrimiento (consultando / N modelos disponibles / error).
  Cada proveedor muestra su **conexión efectiva** con la key enmascarada (`••••` + últimos
  4): `Key de sesión · ••••1234` si hay key guardada en Ajustes, o
  `Variable de entorno ENV · ••••1234` si conecta por entorno; la key de Ajustes tiene
  prioridad sobre la variable de entorno. Las claves se guardan localmente en
  `%USERPROFILE%\.kitsune\preferences.json` (o `KITSUNE_HOME`) entre reinicios (permisos
  restringidos) y las variables de entorno siguen siendo el respaldo. Incluye además un
  override global (API key + Base URL) equivalente a `KITSUNE_API_KEY` / `KITSUNE_BASE_URL`.
- **Modelos**: solo se listan modelos de proveedores con **API activa** (key en Ajustes o
  variable de entorno propia), agrupados por API/proveedor (`model_groups()`), con cabecera
  por grupo (`N mod. · K con key`), capacidad/ventana real publicada o «capacidad
  desconocida», precio y estado `KEY ✓` (visible) u `OCULTO`; cada fila tiene el botón
  `Ocultar`/`Mostrar` para excluir o recuperar el modelo de los selectores del composer y
  de Roles (la lista de ocultos se guarda en `preferences.json`). Botón `Actualizar
  modelos` (consulta todos los proveedores con key o catálogo público); clic para
  seleccionar el modelo activo. Al guardar una conexión se consultan automáticamente los
  modelos disponibles de esa API (`GET /models`, o `/v1/models` en Anthropic) y se
  sustituyen los de ese proveedor. Los modelos gratuitos de OpenCode Zen/Go se excluyen
  porque solo funcionan dentro del cliente OpenCode (HTTP 403 fuera de él). La ventana se
  completa con la caché local de models.dev (`%USERPROFILE%\.kitsune\models_cache.json`); si ninguna fuente la
  publica queda en 0 y la UI muestra «capacidad desconocida».
- **Roles (Sub-agentes)**: perfil automático **Rápido**, **Equilibrado** o **Inteligente**
  (elige entre los modelos con credenciales disponibles) o un modelo explícito agrupado por
  proveedor. `spawn_subagent` recibe `SetSubagentProfile` / `SetSubagentModel` y un modelo
  explícito sin credenciales cae al perfil automático.
- **Extensiones & Skills**: interruptores para reglas (`AGENTS.md`, `KITSUNE.md`,
  `CLAUDE.md`, `INSTRUCTIONS.md`, `.kitsune/`) y skills (`SKILL.md`, `.skills/`,
  `.kitsune/skills/`, `.claude/skills/`), lista de archivos detectados con su estado y
  clic para abrirlos en el Inspector, e interruptor por cada una de las 15 herramientas
  (`N/15 activas`). Incluye dos bloques:
  - **Servidores MCP**: declarados en `.kitsune/mcp.json` (lista o `{ "servers": [...] }`)
    o en plugins; muestra estado, herramientas `mcp__servidor__tool`, interruptor por
    servidor y `Recargar MCP`. En modo Ask las tools MCP piden aprobación; en PLAN están
    bloqueadas.
  - **Plugins**: descubre `.kitsune/plugins/<nombre>/plugin.json` (`name`, `version`,
    `description`, `enabled`, `commands`, `skills`, `mcp`; autodetección de `commands/*.md`
    y `skills/**` si se omiten) con contadores `N comandos · N skills · N MCP`, errores de
    validación y interruptor por plugin. Las rutas declaradas deben permanecer dentro de
    la carpeta del plugin.
- **Memoria y aprendizaje**: tres bloques:
  - **Propuestas pendientes**: skills o recuerdos generados por el agente (cierre de
    tareas verificadas o tool `propose_learning`), con `Aprobar` (crea la skill/recuerdo
    real y archiva la propuesta) y `Rechazar` (la archiva como rechazada).
  - **Recuerdos persistentes**: lista de la memoria de proyecto (`.kitsune/memory/`) y
    global/usuario (`<state_dir>/memory/`, `%USERPROFILE%\.kitsune\memory\`) con ámbito, texto, origen y `Borrar`.
  - **Skills instaladas**: skills cargadas de todas las fuentes con origen
    proyecto/global, apertura en el Inspector y borrado seguro.
- **Atajos**: lista informativa de 16 atajos, incluidos `Ctrl+W`, `Ctrl+Tab` y
  `Ctrl+Shift+Tab`.

---

## 5. Atajos reales (`key_bindings()` en `app.rs`)

| Binding | Contexto GPUI | Acción |
|---|---|---|
| `Ctrl+B` | `KitsuneRoot` | Alterna la sidebar opcional. |
| `Ctrl+T`, `Ctrl+N` | `KitsuneRoot` | Nueva sesión / pestaña. |
| `Ctrl+W` | `KitsuneRoot` | Cierra la pestaña activa (si hay una activa). |
| `Ctrl+Tab` | `KitsuneRoot` | Siguiente pestaña. |
| `Ctrl+Shift+Tab` | `KitsuneRoot` | Pestaña anterior. |
| `Ctrl+P` | `KitsuneRoot` | Abre/cierra la paleta de comandos. |
| `Ctrl+O` | `KitsuneRoot` | Compactación manual del contexto. |
| `Ctrl+E` | `KitsuneRoot` | Alterna el Inspector derecho. |
| `Ctrl+,` | `KitsuneRoot` | Abre/cierra Ajustes. |
| `Esc`, `Ctrl+.` | `KitsuneRoot` | Cierra paleta/menú si están abiertos o detiene el turno en curso. |
| `↑`, `↓` | `KitsunePalette` | Navegación de la paleta. |
| `Esc` | `KitsunePalette` | Cierra la paleta o el menú `≡`. |
| `↑`, `↓` | `KitsuneComposer > Input` | Navegan sugerencias `@`, `/` o paleta; si no aplica, mueven el cursor. |
| `Tab` | `KitsuneComposer > Input` | Acepta sugerencia `/` o `@`; con input vacío alterna PLAN/BUILD; con texto inserta indentación. |
| `Esc` | `KitsuneComposer > Input` | Cierra paleta/menú/slash/mention/modelo o detiene el turno; si no, pasa `Esc` al input. |

Comportamiento adicional en el composer:
- `Enter` sin `Shift`: acepta la sugerencia activa de `/` o `@`; si no hay, envía el
  mensaje.
- `Shift+Enter`: nueva línea.
- `Enter` en el campo de workspace aplica el workspace; en la búsqueda de la paleta
  ejecuta el comando seleccionado.
- El botón `+` inserta `@` y enfoca el composer.
