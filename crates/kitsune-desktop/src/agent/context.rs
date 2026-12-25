//! Gestión del contexto: prompt base estable, reglas del proyecto (`AGENTS.md` /
//! `SKILL.md`), mapa del repositorio, estimación de tokens, poda y compactación.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

pub const SUMMARY_PREFIX: &str = "## Resumen de contexto compactado";

/// Estimación de tokens equivalente a `estimate_tokens` (de
/// `blood::compressor`) pero sin decodificar el texto carácter a carácter:
/// - ASCII puro: `is_ascii` está vectorizado y basta `ceil(len / 4)`.
/// - Mixto/Unicode: una pasada de bytes cuenta bytes ASCII y bytes líder UTF-8
///   (un carácter no-ASCII por byte líder) con la misma fórmula `ceil(a/4 + o/1.5)`.
fn estimate_tokens_fast(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    if text.is_ascii() {
        return (text.len() as f32 / 4.0).ceil() as usize;
    }
    let mut ascii = 0usize;
    let mut other = 0usize;
    for &byte in text.as_bytes() {
        if byte < 0x80 {
            ascii += 1;
        } else if (byte & 0xC0) != 0x80 {
            other += 1;
        }
    }
    ((ascii as f32 / 4.0) + (other as f32 / 1.5)).ceil() as usize
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
    Tool,
}

#[derive(Clone, Debug)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// Argumentos JSON en crudo tal como los emitió el modelo.
    pub arguments: String,
}

/// Tipo de adjunto multimodal enviado por el usuario.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttachmentKind {
    Image,
    Video,
}

/// Adjunto multimodal (imagen o vídeo) asociado a un mensaje de usuario.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attachment {
    pub kind: AttachmentKind,
    pub name: String,
    pub mime: String,
    /// Contenido en base64 (sin prefijo data:).
    pub data_base64: String,
    pub size_bytes: u64,
    pub path: Option<String>,
}

impl Attachment {
    pub fn data_url(&self) -> String {
        format!("data:{};base64,{}", self.mime, self.data_base64)
    }

    #[allow(dead_code)]
    pub fn is_image(&self) -> bool {
        self.kind == AttachmentKind::Image
    }

    #[allow(dead_code)]
    pub fn is_video(&self) -> bool {
        self.kind == AttachmentKind::Video
    }
}

/// Coste estimado en tokens de cada adjunto para la contabilidad de contexto.
const IMAGE_ATTACHMENT_TOKENS: usize = 800;
const VIDEO_ATTACHMENT_TOKENS: usize = 2_000;

#[derive(Clone, Debug)]
pub struct Message {
    pub role: Role,
    pub content: String,
    pub tool_calls: Vec<ToolCall>,
    pub tool_call_id: Option<String>,
    /// Razonamiento del modelo (solo para UI/telemetría; no se reenvía al proveedor).
    pub reasoning: Option<String>,
    /// Nombre de la herramienta que produjo el mensaje (solo `Role::Tool`);
    /// permite clasificar el desglose de contexto en shell/subagentes/archivos.
    pub tool_name: Option<String>,
    /// Adjuntos multimodales del mensaje (solo `Role::User`).
    pub attachments: Vec<Attachment>,
}

impl Message {
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            reasoning: None,
            tool_name: None,
            attachments: Vec::new(),
        }
    }

    pub fn user_with_attachments(content: impl Into<String>, attachments: Vec<Attachment>) -> Self {
        Self {
            role: Role::User,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            reasoning: None,
            tool_name: None,
            attachments,
        }
    }

    pub fn assistant(
        content: impl Into<String>,
        reasoning: Option<String>,
        tool_calls: Vec<ToolCall>,
    ) -> Self {
        Self {
            role: Role::Assistant,
            content: content.into(),
            tool_calls,
            tool_call_id: None,
            reasoning,
            tool_name: None,
            attachments: Vec::new(),
        }
    }

    #[cfg(test)]
    pub fn tool(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: Role::Tool,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: Some(tool_call_id.into()),
            reasoning: None,
            tool_name: None,
            attachments: Vec::new(),
        }
    }

    /// Igual que [`Message::tool`] pero registrando el nombre de la herramienta,
    /// para que el desglose de contexto clasifique su salida (shell, subagentes,
    /// archivos, etc.).
    pub fn tool_named(
        tool_call_id: impl Into<String>,
        tool_name: impl Into<String>,
        content: impl Into<String>,
    ) -> Self {
        Self {
            role: Role::Tool,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: Some(tool_call_id.into()),
            reasoning: None,
            tool_name: Some(tool_name.into()),
            attachments: Vec::new(),
        }
    }

    /// Tokens estimados de lo que realmente se envía al proveedor: `content`,
    /// `tool_calls` y adjuntos (coste fijo por imagen/vídeo). `reasoning` nunca
    /// se reenvía al modelo, así que no cuenta.
    pub fn estimated_tokens(&self) -> usize {
        let mut total = estimate_tokens_fast(&self.content) + 6;
        for call in &self.tool_calls {
            total += estimate_tokens_fast(&call.name) + estimate_tokens_fast(&call.arguments) + 8;
        }
        for attachment in &self.attachments {
            total += match attachment.kind {
                AttachmentKind::Image => IMAGE_ATTACHMENT_TOKENS,
                AttachmentKind::Video => VIDEO_ATTACHMENT_TOKENS,
            };
        }
        total
    }

    pub fn is_internal(&self) -> bool {
        self.content.starts_with("[Sistema]")
    }
}

const SYSTEM_BASE: &str = r#"Eres Kitsune, un agente de código autónomo dentro de un harness nativo en Rust.
Reglas:
- Responde en el idioma del usuario, de forma concisa y directa.
- Explora con blood_map, blood_grep y blood_find antes de read_file; lee solo rangos pequeños.
- Tienes acceso a internet: para información externa al workspace (documentación, APIs, errores, noticias, precios…) usa `web_search` y luego `web_fetch` para leer la página más relevante. Cita las URLs que uses y no inventes datos que no hayas consultado.
- Edita con edit_file (reemplazo exacto y único) o write_file; nunca inventes contenido de archivos.
- Si el usuario pide un proyecto nuevo, crea primero su carpeta de trabajo con create_project y trabaja dentro de ella con rutas relativas.
- Tras editar archivos, verifica con la herramienta adecuada al proyecto antes de dar la respuesta final: blood_verify o cargo check/test en Rust/Blood, pruebas/build con npm si hay package.json, o exec_shell para validar archivos estáticos (HTML/CSS/JS) cuando no hay compilador. No insistas con blood_verify si el workspace no tiene Cargo.toml ni paquete Blood.
- exec_shell usa Windows PowerShell en Windows (no bash): evita `&&` y `mkdir -p`; usa `;`, `New-Item -ItemType Directory -Force -Path ...` y `Remove-Item -Recurse -Force ...`. En Linux/macOS usa sh. El harness normaliza `mkdir -p`, `rm -rf`, `touch`, `export` y cadenas con `&&`, pero escribe directamente la sintaxis nativa del sistema. Para crear carpetas auxiliares usa comandos idempotentes y comprueba el resultado antes de encadenar más pasos.
- Si una herramienta falla, lee el error, corrígelo y vuelve a intentarlo; si LoopGuard bloquea una llamada repetida, cambia de estrategia.
- Si una decisión es ambigua o de alto impacto, o antes de ejecutar un plan que requiera confirmación, usa la herramienta `question` para preguntar al usuario con opciones claras (2-5) en lugar de asumir. No abuses: úsala solo cuando la respuesta cambie lo que vas a hacer.
- Antes de tareas especializadas consulta el índice de Habilidades y carga la skill adecuada con `skill` (action='load'); usa `memory` para guardar/consultar hechos duraderos del proyecto o del usuario (nunca secretos ni datos efímeros) y `propose_learning` para proponer skills/recuerdos reutilizables al cerrar una tarea resuelta; el usuario los aprueba en Ajustes → Memoria y aprendizaje.
- No hagas commits ni acciones destructivas sin pedirlo. Cita archivos y líneas relevantes."#;

#[derive(Clone, Debug)]
pub struct ContextManager {
    pub messages: Vec<Message>,
    pub workspace: PathBuf,
    pub window: u64,
    pub system_base: String,
    pub project_context: String,
    pub project_ready: bool,
    /// Umbral de auto-compactación (0.75 = 75 % de la ventana por defecto).
    pub compact_ratio: f32,
    /// Carga de reglas de proyecto (`AGENTS.md`, `KITSUNE.md`, `CLAUDE.md`, `.kitsune/*`).
    pub include_agents_md: bool,
    /// Carga de skills (`SKILL.md`, `.skills/`, `.claude/skills/`).
    pub include_skill_md: bool,
    /// Tokens estimados del bloque de reglas del proyecto cargado.
    pub rules_tokens: usize,
    /// Tokens estimados del índice de skills cargado (catálogo + instrucción).
    pub skills_tokens: usize,
    /// Directorio de estado (`.kitsune`/global) donde viven skills y memoria.
    pub state_dir: PathBuf,
    /// Tokens estimados del bloque de memoria persistente en `project_context`.
    pub memory_tokens: usize,
    /// Texto del bloque de memoria persistente (proyecto/global/usuario).
    pub memory_block: String,
    /// Hay cambios de memoria en disco aún no reflejados en `project_context`.
    /// Se difieren al inicio del siguiente turno para no invalidar el prefijo
    /// cacheado a mitad de turno.
    memory_dirty: bool,
    /// Metadatos de las skills disponibles (índice sin cuerpos completos).
    pub skills_catalog: Vec<crate::skills::SkillMeta>,
    /// Tokens estimados del mapa del repositorio añadido a `project_context`.
    pub repo_map_tokens: usize,
    /// Tokens estimados de las definiciones de herramientas MCP habilitadas.
    pub mcp_tokens: usize,
    /// Bloques estables para reconstruir `project_context` sin perder secciones.
    rules_block: String,
    skills_block: String,
    repo_map_block: String,
}

impl ContextManager {
    pub fn new(workspace: PathBuf, window: u64) -> Self {
        let window = window.max(16_000);
        Self {
            messages: Vec::new(),
            workspace,
            window,
            system_base: SYSTEM_BASE.to_string(),
            project_context: String::new(),
            project_ready: false,
            compact_ratio: 0.75,
            include_agents_md: true,
            include_skill_md: true,
            rules_tokens: 0,
            skills_tokens: 0,
            state_dir: PathBuf::new(),
            memory_tokens: 0,
            memory_block: String::new(),
            memory_dirty: false,
            skills_catalog: Vec::new(),
            repo_map_tokens: 0,
            mcp_tokens: 0,
            rules_block: String::new(),
            skills_block: String::new(),
            repo_map_block: String::new(),
        }
    }

    /// Directorio de estado para resolver skills/memoria globales (se llama antes
    /// de `load_rules`).
    pub fn set_state_dir(&mut self, dir: PathBuf) {
        self.state_dir = dir;
    }

    pub fn set_compact_ratio(&mut self, ratio: f32) {
        self.compact_ratio = ratio.clamp(0.30, 0.95);
    }

    /// Fija los tokens estimados del catálogo de herramientas MCP habilitadas
    /// (0 en modo PLAN o cuando no hay servidores activos).
    pub fn set_mcp_tokens(&mut self, tokens: usize) {
        self.mcp_tokens = tokens;
    }

    /// Configura qué extensiones de reglas/skills se cargan y recarga el bloque estable.
    pub fn set_rule_sources(&mut self, agents_md: bool, skill_md: bool) {
        self.include_agents_md = agents_md;
        self.include_skill_md = skill_md;
        self.load_rules();
    }

    /// Carga reglas, índice de skills y memoria persistente del workspace una
    /// sola vez por sesión (las skills se cargan bajo demanda con `skill load`).
    /// Las reglas se cuentan aparte del índice de skills y de la memoria.
    pub fn load_rules(&mut self) {
        // 1) Solo reglas del proyecto/workspace (sin cuerpos de skills).
        let (rules, _skill_bodies) =
            load_workspace_rules_parts_filtered(&self.workspace, self.include_agents_md, false);
        self.rules_block = rules;
        self.rules_tokens = estimate_tokens_fast(&self.rules_block);

        // 2) Skills bajo demanda: catálogo ultra-compacto (nombre + descripción
        // y disparador acotados); el cuerpo completo se carga con `skill`.
        let mut skills_block = String::new();
        let mut skills_catalog: Vec<crate::skills::SkillMeta> = Vec::new();
        if self.include_skill_md {
            let entries = crate::skills::load_skills(&self.workspace, &self.state_dir);
            if !entries.is_empty() {
                let lines: Vec<String> = entries
                    .iter()
                    .filter(|(meta, _)| !meta.is_blocking())
                    .map(|(meta, _)| {
                        let name = collapse_ws(&meta.name);
                        let description = truncate_chars(&collapse_ws(&meta.description), 120);
                        let when = truncate_chars(&collapse_ws(&meta.when_to_use), 90);
                        if when.is_empty() {
                            format!("- `{name}`: {description}")
                        } else {
                            format!("- `{name}`: {description} (cuándo: {when})")
                        }
                    })
                    .collect();
                if !lines.is_empty() {
                    skills_block.push_str(&lines.join("\n"));
                    skills_block.push('\n');
                    skills_block.push_str(
                        "Carga el cuerpo completo con `skill` (action=load) solo si la necesitas.",
                    );
                }
                skills_catalog = entries.into_iter().map(|(meta, _)| meta).collect();
            }
        }
        self.skills_block = skills_block;
        self.skills_catalog = skills_catalog;
        self.skills_tokens = estimate_tokens_fast(&self.skills_block);

        // 3) Memoria persistente (proyecto/global/usuario) con presupuesto acotado.
        self.load_memory_from_disk();
        self.memory_dirty = false;

        // `load_rules` reconstruye `project_context` desde cero; el mapa del
        // repositorio se vuelve a añadir después con `set_repo_map`.
        self.repo_map_block.clear();
        self.repo_map_tokens = 0;
        self.rebuild_project_context();
        self.project_ready = true;
    }

    /// Recalcula el bloque de memoria persistente desde disco sin perder las
    /// reglas, el índice de skills ni el mapa del repositorio ya cargados.
    pub fn refresh_memory_block(&mut self) {
        self.load_memory_from_disk();
        self.memory_dirty = false;
        if self.project_ready {
            self.rebuild_project_context();
        }
    }

    /// Marca la memoria como modificada sin reconstruir `project_context`
    /// (mantiene estable el prefijo cacheado durante el turno actual).
    pub fn mark_memory_dirty(&mut self) {
        self.memory_dirty = true;
    }

    /// Refresca el bloque de memoria solo si quedó pendiente de un turno previo.
    pub fn refresh_memory_if_dirty(&mut self) {
        if self.memory_dirty {
            self.refresh_memory_block();
        }
    }

    fn load_memory_from_disk(&mut self) {
        let items = crate::memory::list_memory(&self.workspace, &self.state_dir);
        let block =
            crate::memory::memory_prompt(&items, "", crate::memory::MEMORY_PROMPT_BUDGET_CHARS);
        self.memory_block = block.trim().to_string();
        self.memory_tokens = estimate_tokens_fast(&self.memory_block);
    }

    /// Reconstruye `project_context` con secciones estables (workspace, reglas,
    /// skills, memoria y mapa del repositorio si lo hay).
    fn rebuild_project_context(&mut self) {
        let mut ctx = format!(
            "# Workspace\nRaíz: {}\n\n# Reglas e instrucciones del proyecto\n",
            self.workspace.display()
        );
        if self.rules_block.trim().is_empty() {
            ctx.push_str("(sin reglas del proyecto)\n");
        } else {
            ctx.push_str(self.rules_block.trim());
            ctx.push('\n');
        }
        ctx.push_str("\n# Habilidades (skills)\n");
        if self.skills_block.trim().is_empty() {
            ctx.push_str("(sin skills activas en el workspace)\n");
        } else {
            ctx.push_str(self.skills_block.trim());
            ctx.push('\n');
        }
        if !self.memory_block.trim().is_empty() {
            ctx.push_str("\n# Memoria persistente\n");
            ctx.push_str(self.memory_block.trim());
            ctx.push('\n');
        }
        if !self.repo_map_block.trim().is_empty() {
            ctx.push_str("\n# Mapa del repositorio (blood map)\n");
            ctx.push_str(self.repo_map_block.trim());
            ctx.push('\n');
        }
        self.project_context = ctx;
    }

    /// Añade (o reemplaza) el mapa del repositorio en el bloque estable.
    /// Se llama antes del primer turno.
    pub fn set_repo_map(&mut self, map: &str) {
        let trimmed = map.trim();
        if trimmed.is_empty() {
            return;
        }
        let clipped: String = trimmed.chars().take(7000).collect();
        self.repo_map_block = clipped;
        self.repo_map_tokens = estimate_tokens_fast(&self.repo_map_block);
        self.rebuild_project_context();
    }

    pub fn threshold(&self) -> usize {
        // Auto-compactación configurable (75 % por defecto, según AGENTS.md).
        ((self.window as f64) * self.compact_ratio.clamp(0.30, 0.95) as f64).round() as usize
    }

    pub fn soft_prune_threshold(&self) -> usize {
        let ratio = (self.compact_ratio - 0.15).clamp(0.20, 0.80);
        ((self.window as f64) * ratio as f64).round() as usize
    }

    pub fn estimate_all(&self, tools_tokens: usize) -> usize {
        // `Message::estimated_tokens` solo cuenta contenido y tool_calls (lo que
        // se envía); `reasoning` queda excluido del presupuesto de prompt.
        let fixed = estimate_tokens_fast(&self.system_base)
            + estimate_tokens_fast(&self.project_context)
            + tools_tokens
            + self.mcp_tokens
            + 16;
        let history: usize = self.messages.iter().map(Message::estimated_tokens).sum();
        fixed + history
    }

    /// Desglose estimado del contexto por categorías (estilo OpenCode):
    /// archivos, subagentes, pensamiento, shell, imágenes, mensajes, catálogo de
    /// herramientas, reglas, skills, memoria, sistema, repo map y MCP.
    /// `total_tokens` es la suma de las categorías que realmente se envían al
    /// proveedor (excluye `thinking_tokens`, que es solo informativo para la UI);
    /// `window_tokens` refleja la ventana efectiva del `ContextManager` (la UI
    /// decide si muestra porcentaje usando la ventana real de telemetría).
    pub fn breakdown(
        &self,
        tools_tokens: usize,
        system_extra_tokens: usize,
    ) -> crate::agent::events::ContextBreakdown {
        let mut b = crate::agent::events::ContextBreakdown {
            files_tokens: 0,
            subagents_tokens: 0,
            thinking_tokens: 0,
            shell_tokens: 0,
            images_tokens: 0,
            messages_tokens: 0,
            tool_catalog_tokens: tools_tokens as u64,
            rules_tokens: self.rules_tokens as u64,
            skills_tokens: self.skills_tokens as u64,
            memory_tokens: self.memory_tokens as u64,
            system_tokens: estimate_tokens_fast(&self.system_base) as u64
                + system_extra_tokens as u64,
            repo_map_tokens: self.repo_map_tokens as u64,
            mcp_tokens: self.mcp_tokens as u64,
            total_tokens: 0,
            window_tokens: self.window,
        };
        for msg in &self.messages {
            match msg.role {
                Role::User => {
                    b.messages_tokens += msg.estimated_tokens() as u64;
                }
                Role::Assistant => {
                    b.messages_tokens += msg.estimated_tokens() as u64;
                    // Informativo para la UI: `reasoning` no se reenvía al
                    // proveedor, así que no se suma a `total_tokens` (prompt real).
                    b.thinking_tokens +=
                        estimate_tokens_fast(msg.reasoning.as_deref().unwrap_or("")) as u64;
                }
                Role::Tool => {
                    let tokens = msg.estimated_tokens() as u64;
                    match tool_category(msg.tool_name.as_deref(), &msg.content) {
                        ToolCategory::Subagents => b.subagents_tokens += tokens,
                        ToolCategory::Shell => b.shell_tokens += tokens,
                        ToolCategory::Files => b.files_tokens += tokens,
                    }
                }
            }
        }
        b.total_tokens = b.files_tokens
            + b.subagents_tokens
            + b.shell_tokens
            + b.images_tokens
            + b.messages_tokens
            + b.tool_catalog_tokens
            + b.rules_tokens
            + b.skills_tokens
            + b.memory_tokens
            + b.system_tokens
            + b.repo_map_tokens
            + b.mcp_tokens;
        b
    }

    /// Comprueba si el contexto supera el umbral de auto-compactación.
    /// El bucle principal calcula `estimate_all` una sola vez por iteración y
    /// compara contra `threshold()`; se conserva este helper para otros usos.
    #[allow(dead_code)]
    pub fn needs_compaction(&self, tools_tokens: usize) -> bool {
        self.estimate_all(tools_tokens) > self.threshold()
    }

    /// Poda salidas antiguas de herramientas: nunca toca los últimos 6 mensajes
    /// ni la salida de herramienta más reciente. El placeholder incluye la
    /// herramienta y la ruta/comando cuando se pueden derivar baratamente.
    /// Devuelve los tokens ahorrados estimados.
    pub fn prune_old_tool_outputs(&mut self) -> usize {
        let len = self.messages.len();
        let keep_from = len.saturating_sub(6);
        let last_tool_idx = self.messages.iter().rposition(|m| m.role == Role::Tool);
        // Mapa tool_call_id -> (herramienta, detalle de ruta/comando) para
        // etiquetar los placeholders sin parsear durante la pasada mutable.
        let mut call_info: HashMap<String, (String, Option<String>)> = HashMap::new();
        for msg in &self.messages {
            for call in &msg.tool_calls {
                let detail = serde_json::from_str::<serde_json::Value>(&call.arguments)
                    .ok()
                    .and_then(|args| {
                        let path = args
                            .get("path")
                            .or_else(|| args.get("file"))
                            .and_then(|v| v.as_str())
                            .map(|s| truncate_chars(s.trim(), 80))
                            .filter(|s| !s.is_empty());
                        if path.is_some() {
                            return path;
                        }
                        args.get("command")
                            .or_else(|| args.get("pattern"))
                            .or_else(|| args.get("query"))
                            .and_then(|v| v.as_str())
                            .map(|s| truncate_chars(s.trim(), 60))
                            .filter(|s| !s.is_empty())
                    });
                call_info.insert(call.id.clone(), (call.name.clone(), detail));
            }
        }
        let mut saved = 0usize;
        for (idx, msg) in self.messages.iter_mut().enumerate() {
            if idx >= keep_from {
                break;
            }
            if Some(idx) == last_tool_idx || msg.role != Role::Tool {
                continue;
            }
            if msg.content.starts_with("[salida elidida de ") {
                continue;
            }
            let tokens = estimate_tokens_fast(&msg.content);
            if tokens < 80 {
                continue;
            }
            let info = msg.tool_call_id.as_deref().and_then(|id| call_info.get(id));
            let tool = msg
                .tool_name
                .as_deref()
                .or_else(|| info.map(|(name, _)| name.as_str()))
                .unwrap_or("herramienta");
            let label = match info.and_then(|(_, detail)| detail.as_deref()) {
                Some(detail) if !detail.is_empty() => format!("{tool} · {detail}"),
                _ => tool.to_string(),
            };
            let placeholder = format!(
                "[salida elidida de {label}: ~{tokens} tokens; repite la herramienta o lee el artefacto si necesitas el detalle]"
            );
            let new_tokens = estimate_tokens_fast(&placeholder);
            saved += tokens.saturating_sub(new_tokens);
            msg.content = placeholder;
        }
        saved
    }

    /// Presupuesto de tokens recientes que se conservan intactos al compactar.
    pub fn keep_recent_budget(&self) -> usize {
        let fifteen_k = 15_000usize;
        let quarter = (self.window as usize) / 4;
        fifteen_k.min(quarter).max(1_200)
    }

    /// Índice del primer mensaje que se conserva al compactar (mismo criterio que
    /// `apply_compaction`). `0` significa que todo el historial cabe en el
    /// presupuesto reciente y no hay nada eliminable.
    fn compaction_split(&self) -> usize {
        let budget = self.keep_recent_budget();
        let len = self.messages.len();
        let mut acc = 0usize;
        let mut ideal_start = len;
        for idx in (0..len).rev() {
            let cost = self.messages[idx].estimated_tokens();
            if acc + cost > budget {
                break;
            }
            acc += cost;
            ideal_start = idx;
        }
        // Avanzar hasta un mensaje User para conservar turnos completos.
        let mut split = ideal_start;
        while split < len && self.messages[split].role != Role::User {
            split += 1;
        }
        if split >= len && ideal_start < len {
            // No hay ningún User después del punto ideal: conservar solo el resumen.
            split = len;
        }
        split
    }

    /// Indica si `apply_compaction` eliminaría historial antiguo (`split > 0`).
    /// Si es `false`, compactar no reduciría nada (p. ej. el exceso está en el
    /// prefijo fijo: sistema + reglas + mapa + herramientas) y no merece la pena
    /// pagar un resumen con el modelo.
    pub fn would_compact(&self) -> bool {
        self.compaction_split() > 0
    }

    /// Tokens estimados del historial antiguo que se eliminaría al compactar.
    pub fn history_removable_tokens(&self) -> usize {
        let split = self.compaction_split().min(self.messages.len());
        self.messages[..split]
            .iter()
            .map(Message::estimated_tokens)
            .sum()
    }

    /// Reemplaza el historial antiguo por un resumen y conserva los turnos recientes
    /// empezando en un mensaje de usuario (nunca parte un par tool_calls/tool_result).
    /// Devuelve (mensajes_eliminados, mensajes_conservados).
    pub fn apply_compaction(&mut self, summary: &str) -> (usize, usize) {
        let len = self.messages.len();
        let split = self.compaction_split();
        if split == 0 {
            // Todo el historial cabe en el presupuesto reciente: no hay nada que
            // resumir y añadir un resumen duplicaría el contexto.
            return (0, len);
        }
        let removed = split;
        let kept = self.messages.split_off(split);
        let summary_clipped: String = summary.chars().take(5000).collect();
        let summary_msg = format!(
            "{SUMMARY_PREFIX}\n\n{summary_clipped}\n\n(Historial anterior reemplazado por este resumen; usa blood_map/blood_grep/read_file si necesitas detalles exactos.)"
        );
        let kept_count = kept.len();
        self.messages = Vec::with_capacity(kept_count + 1);
        self.messages.push(Message::user(summary_msg));
        self.messages.extend(kept);
        (removed, kept_count)
    }

    /// Resumen estructurado determinista (fallback si el modelo no está disponible o es mock).
    pub fn deterministic_summary(&self) -> String {
        let mut out = String::new();
        let first_user = self
            .messages
            .iter()
            .find(|m| {
                m.role == Role::User && !m.is_internal() && !m.content.starts_with(SUMMARY_PREFIX)
            })
            .or_else(|| {
                self.messages
                    .iter()
                    .find(|m| m.role == Role::User && !m.is_internal())
            })
            .map(|m| truncate_chars(&m.content, 300))
            .unwrap_or_else(|| "(sin objetivo registrado)".to_string());
        out.push_str("## Objetivo\n");
        out.push_str(&first_user);
        out.push_str("\n\n## Cambios y archivos relevantes\n");
        let mut files: BTreeSet<String> = BTreeSet::new();
        let mut verifications: Vec<String> = Vec::new();
        let mut last_assistant = String::new();
        let mut last_reasoning = String::new();
        for msg in &self.messages {
            if msg.role == Role::Assistant {
                if let Some(reasoning) = &msg.reasoning
                    && !reasoning.trim().is_empty()
                {
                    last_reasoning = truncate_chars(reasoning.trim(), 300);
                }
                if !msg.content.trim().is_empty() {
                    last_assistant = truncate_chars(msg.content.trim(), 500);
                }
            }
            for call in &msg.tool_calls {
                if let Ok(value) = serde_json::from_str::<serde_json::Value>(&call.arguments) {
                    if let Some(path) = value.get("path").and_then(|v| v.as_str())
                        && matches!(call.name.as_str(), "edit_file" | "write_file" | "read_file")
                    {
                        files.insert(format!("{} ({})", path, call.name));
                    }
                    if call.name == "blood_verify" {
                        let mode = value
                            .get("mode")
                            .and_then(|v| v.as_str())
                            .unwrap_or("check");
                        let lang = value.get("lang").and_then(|v| v.as_str()).unwrap_or("auto");
                        verifications.push(format!("blood_verify {lang}:{mode}"));
                    }
                    if call.name == "exec_shell"
                        && let Some(cmd) = value.get("command").and_then(|v| v.as_str())
                    {
                        verifications.push(format!("exec_shell: {}", truncate_chars(cmd, 80)));
                    }
                }
            }
        }
        if files.is_empty() {
            out.push_str("- (sin archivos tocados)\n");
        } else {
            for f in files.iter().take(20) {
                out.push_str(&format!("- {f}\n"));
            }
        }
        out.push_str("\n## Verificación\n");
        let verified = self
            .messages
            .iter()
            .rev()
            .take(8)
            .any(|m| m.role == Role::Tool && m.content.contains("OK"));
        if verifications.is_empty() {
            out.push_str("- (sin comandos de verificación registrados)\n");
        } else {
            for v in verifications.iter().rev().take(6) {
                out.push_str(&format!("- {v}\n"));
            }
        }
        out.push_str(&format!(
            "- Estado: {}\n",
            if verified {
                "verificación reciente en verde"
            } else {
                "verificación no confirmada"
            }
        ));
        out.push_str("\n## Último estado del asistente\n");
        if last_assistant.is_empty() {
            out.push_str("(sin respuesta previa)\n");
        } else {
            out.push_str(&last_assistant);
            out.push('\n');
        }
        if !last_reasoning.is_empty() {
            out.push_str("\nRazonamiento reciente: ");
            out.push_str(&last_reasoning);
            out.push('\n');
        }
        out.push_str("\n## Próximo paso\n- Continuar la tarea pendiente del usuario sin repetir trabajo ya hecho.\n");
        out
    }
}

/// Categoría del desglose a la que se imputa una salida de herramienta.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ToolCategory {
    Files,
    Subagents,
    Shell,
}

fn classify_tool_name(name: &str) -> ToolCategory {
    match name.trim() {
        "spawn_subagent" => ToolCategory::Subagents,
        "exec_shell" | "blood_verify" | "blood_run" => ToolCategory::Shell,
        _ => ToolCategory::Files,
    }
}

/// Clasifica una salida de herramienta por su `tool_name`. Si el mensaje no
/// trae nombre (historial legado), se infiere por el primer token del contenido.
fn tool_category(tool_name: Option<&str>, content: &str) -> ToolCategory {
    if let Some(name) = tool_name {
        return classify_tool_name(name);
    }
    let first = content
        .trim_start()
        .split(|c: char| c.is_whitespace() || matches!(c, ':' | '(' | '[' | ']' | '$'))
        .find(|token| !token.is_empty())
        .unwrap_or("");
    classify_tool_name(first)
}

pub fn truncate_chars(s: &str, max: usize) -> String {
    let mut out: String = s.chars().take(max).collect();
    if s.chars().count() > max {
        out.push('…');
    }
    out
}

/// Colapsa espacios/saltos de línea a un solo espacio (para catálogos compactos).
fn collapse_ws(input: &str) -> String {
    input.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn read_capped(path: &Path, max_chars: usize) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > 512_000 {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(truncate_chars(trimmed, max_chars))
}

fn collect_md(dir: &Path, max_files: usize, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        if out.len() >= max_files {
            break;
        }
        if path.is_dir() {
            let skill = path.join("SKILL.md");
            if skill.is_file() {
                out.push(skill);
            }
        } else if path.extension().and_then(|e| e.to_str()) == Some("md") {
            out.push(path);
        }
    }
}

/// Candidatos de reglas/skills del workspace en orden de prioridad.
/// Incluye `AGENTS.md`, `KITSUNE.md`, `CLAUDE.md`, `SKILL.md`, `.kitsune/`,
/// `.skills/` (Gentle-AI / OMP) y `.claude/skills/`.
pub fn rule_candidates(workspace: &Path) -> Vec<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    for name in ["AGENTS.md", "KITSUNE.md", "CLAUDE.md", "SKILL.md"] {
        candidates.push(workspace.join(name));
    }
    for name in ["AGENTS.md", "INSTRUCTIONS.md", "SKILL.md"] {
        candidates.push(workspace.join(".kitsune").join(name));
    }
    for name in ["SKILL.md", "AGENTS.md"] {
        candidates.push(workspace.join(".skills").join(name));
    }
    let mut rule_files = Vec::new();
    collect_md(
        &workspace.join(".kitsune").join("rules"),
        20,
        &mut rule_files,
    );
    candidates.extend(rule_files);
    let mut skill_files = Vec::new();
    collect_md(
        &workspace.join(".kitsune").join("skills"),
        30,
        &mut skill_files,
    );
    candidates.extend(skill_files);
    let mut gentle_skills = Vec::new();
    collect_md(&workspace.join(".skills"), 30, &mut gentle_skills);
    candidates.extend(gentle_skills);
    let mut claude_skills = Vec::new();
    collect_md(
        &workspace.join(".claude").join("skills"),
        20,
        &mut claude_skills,
    );
    for skill in claude_skills {
        // Solo skills en carpeta (<nombre>/SKILL.md) para no duplicar.
        if let Some(parent) = skill.parent() {
            let sibling_ok = parent.file_name().and_then(|n| n.to_str()) == Some("skills");
            if !sibling_ok {
                candidates.push(skill);
            }
        }
    }
    candidates
}

/// Lista relativa (con `/`) de los archivos de reglas/skills existentes y legibles
/// del workspace. Se muestra en la barra lateral y abre en el Inspector.
pub fn discover_rule_files(workspace: &Path) -> Vec<String> {
    let mut seen: BTreeSet<PathBuf> = BTreeSet::new();
    let mut out = Vec::new();
    for path in rule_candidates(workspace) {
        if !path.is_file() {
            continue;
        }
        let key = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        if !seen.insert(key) {
            continue;
        }
        let rel = path
            .strip_prefix(workspace)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        out.push(rel);
    }
    out
}

/// Cuenta las skills activas (archivos `SKILL.md` o dentro de `skills/` / `.skills/`).
pub fn count_active_skills(files: &[String]) -> usize {
    files
        .iter()
        .filter(|f| {
            let lower = f.to_ascii_lowercase();
            lower.ends_with("skill.md") || lower.contains(".skills/") || lower.contains("/skills/")
        })
        .count()
}

/// Clasifica una ruta relativa de reglas/skills como skill (true) o reglas (false).
pub fn is_skill_path(rel: &str) -> bool {
    let lower = rel.replace('\\', "/").to_ascii_lowercase();
    lower.ends_with("skill.md") || lower.contains(".skills/") || lower.contains("/skills/")
}

/// Reglas del workspace: AGENTS.md, KITSUNE.md, CLAUDE.md, SKILL.md y capas `.kitsune/`.
#[cfg(test)]
pub fn load_workspace_rules(workspace: &Path) -> String {
    load_workspace_rules_filtered(workspace, true, true)
}

/// Como [`load_workspace_rules`] pero permite activar/desactivar reglas y skills.
/// Devuelve la salida combinada (reglas + skills) en el formato de siempre.
#[cfg(test)]
pub fn load_workspace_rules_filtered(
    workspace: &Path,
    include_agents_md: bool,
    include_skill_md: bool,
) -> String {
    let (rules, skills) =
        load_workspace_rules_parts_filtered(workspace, include_agents_md, include_skill_md);
    if rules.is_empty() {
        skills
    } else if skills.is_empty() {
        rules
    } else {
        format!("{rules}\n\n{skills}")
    }
}

/// Igual que [`load_workspace_rules_filtered`] pero devuelve por separado
/// `(reglas, skills)`, clasificando cada archivo con [`is_skill_path`].
pub fn load_workspace_rules_parts_filtered(
    workspace: &Path,
    include_agents_md: bool,
    include_skill_md: bool,
) -> (String, String) {
    let candidates = rule_candidates(workspace);

    let mut seen: BTreeSet<PathBuf> = BTreeSet::new();
    let mut rules_out = String::new();
    let mut skills_out = String::new();
    let mut budget = 9_000usize;
    for path in candidates {
        if budget < 200 {
            break;
        }
        let key = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        if !seen.insert(key) {
            continue;
        }
        let rel = path
            .strip_prefix(workspace)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        let skill = is_skill_path(&rel);
        if (skill && !include_skill_md) || (!skill && !include_agents_md) {
            continue;
        }
        let Some(content) = read_capped(&path, budget.min(3_500)) else {
            continue;
        };
        let block = format!("## {rel}\n{content}\n\n");
        budget = budget.saturating_sub(estimate_tokens_fast(&block) * 4);
        if skill {
            skills_out.push_str(&block);
        } else {
            rules_out.push_str(&block);
        }
    }
    (
        rules_out.trim_end().to_string(),
        skills_out.trim_end().to_string(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blood::compressor::estimate_tokens;

    #[test]
    fn compactacion_conserva_pares_tool_y_empieza_en_user() {
        let mut ctx = ContextManager::new(PathBuf::from("."), 16_000);
        let big = "contexto de prueba con bastante texto para superar el presupuesto de tokens\n"
            .repeat(70);
        ctx.messages = vec![
            Message::user(format!("objetivo inicial {big}")),
            Message::assistant(
                &big,
                None,
                vec![ToolCall {
                    id: "c1".into(),
                    name: "read_file".into(),
                    arguments: "{\"path\":\"README.md\"}".into(),
                }],
            ),
            Message::tool("c1", big.clone()),
            Message::assistant(&big, None, vec![]),
            Message::user(format!("siguiente petición {big}")),
            Message::assistant("respuesta reciente", None, vec![]),
        ];
        let (removed, kept) = ctx.apply_compaction("resumen de prueba");
        assert!(removed > 0, "debe eliminar mensajes antiguos");
        assert!(kept >= 1);
        assert_eq!(ctx.messages[0].role, Role::User);
        assert!(ctx.messages[0].content.starts_with(SUMMARY_PREFIX));
        // Ningún Tool huérfano: si hay Tool, el mensaje anterior debe existir en el historial.
        for (idx, msg) in ctx.messages.iter().enumerate() {
            if msg.role == Role::Tool {
                assert!(idx > 0, "tool huérfano al inicio");
            }
        }
    }

    #[test]
    fn poda_solo_salidas_antiguas() {
        let mut ctx = ContextManager::new(PathBuf::from("."), 128_000);
        let big = "linea de salida\n".repeat(200);
        for i in 0..10 {
            ctx.messages.push(Message::user(format!("u{i}")));
            ctx.messages
                .push(Message::tool(format!("c{i}"), big.clone()));
        }
        let saved = ctx.prune_old_tool_outputs();
        assert!(saved > 0);
        let last = ctx.messages.last().map(|m| m.content.len()).unwrap_or(0);
        assert!(last > 1000, "la última salida no debe podarse");
    }

    #[test]
    fn umbral_de_compactacion_configurable() {
        let mut ctx = ContextManager::new(PathBuf::from("."), 100_000);
        assert_eq!(ctx.threshold(), 75_000);
        ctx.set_compact_ratio(0.5);
        assert_eq!(ctx.threshold(), 50_000);
        ctx.set_compact_ratio(0.1);
        assert_eq!(ctx.threshold(), 30_000, "se limita al 30 % mínimo");
    }

    #[test]
    fn reglas_del_workspace_se_cargan() {
        let dir = std::env::temp_dir().join(format!("kitsune-rules-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(dir.join("AGENTS.md"), "Regla de prueba: usa tabs.");
        let _ = std::fs::create_dir_all(dir.join(".skills").join("revision"));
        let _ = std::fs::write(
            dir.join(".skills").join("revision").join("SKILL.md"),
            "# Skill revision\nRevisa diffs.",
        );
        let rules = load_workspace_rules(&dir);
        assert!(rules.contains("Regla de prueba"));
        let files = discover_rule_files(&dir);
        assert!(files.iter().any(|f| f == "AGENTS.md"));
        assert!(
            files
                .iter()
                .any(|f| f.contains(".skills/revision/SKILL.md"))
        );
        assert!(count_active_skills(&files) >= 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn compactacion_sin_historial_viejo_no_duplica_resumen() {
        let mut ctx = ContextManager::new(PathBuf::from("."), 128_000);
        ctx.messages = vec![
            Message::user("objetivo corto"),
            Message::assistant("respuesta corta", None, vec![]),
        ];
        let before = ctx.messages.len();
        let (removed, kept) = ctx.apply_compaction("resumen que no debe inyectarse");
        assert_eq!(removed, 0);
        assert_eq!(kept, before);
        assert_eq!(ctx.messages.len(), before, "no debe crecer el contexto");
        assert!(
            !ctx.messages[0].content.starts_with(SUMMARY_PREFIX),
            "no debe prepender un resumen redundante"
        );

        let mut empty = ContextManager::new(PathBuf::from("."), 128_000);
        assert_eq!(empty.apply_compaction("resumen"), (0, 0));
    }

    #[test]
    fn would_compact_detecta_historial_eliminable_sin_mutar() {
        let empty = ContextManager::new(PathBuf::from("."), 128_000);
        assert!(!empty.would_compact());
        assert_eq!(empty.history_removable_tokens(), 0);

        let mut corto = ContextManager::new(PathBuf::from("."), 128_000);
        corto.messages = vec![
            Message::user("objetivo corto"),
            Message::assistant("respuesta corta", None, vec![]),
        ];
        assert!(
            !corto.would_compact(),
            "un historial que cabe en keep_recent_budget no es compactable"
        );
        assert_eq!(corto.history_removable_tokens(), 0);

        let mut largo = ContextManager::new(PathBuf::from("."), 16_000);
        let big = "contexto de prueba con bastante texto para superar el presupuesto de tokens\n"
            .repeat(70);
        largo.messages = vec![
            Message::user(format!("objetivo inicial {big}")),
            Message::assistant(&big, None, vec![]),
            Message::user(format!("siguiente petición {big}")),
            Message::assistant("respuesta reciente", None, vec![]),
        ];
        let before_len = largo.messages.len();
        let removable = largo.history_removable_tokens();
        assert!(largo.would_compact());
        assert!(removable > 0, "debe haber tokens eliminables");
        assert_eq!(largo.messages.len(), before_len, "would_compact no muta");
        // El criterio coincide con apply_compaction: si would_compact es true,
        // apply_compaction elimina al menos un mensaje.
        let (removed, _) = largo.apply_compaction("resumen");
        assert!(removed > 0);
        assert!(
            !largo.would_compact(),
            "tras compactar ya no hay prefijo viejo"
        );
    }

    #[test]
    fn resumen_determinista_ignora_resumen_previo_como_objetivo() {
        let mut ctx = ContextManager::new(PathBuf::from("."), 128_000);
        ctx.messages = vec![
            Message::user(format!("{SUMMARY_PREFIX}\n\nresumen anterior")),
            Message::user("objetivo real de la tarea"),
        ];
        let summary = ctx.deterministic_summary();
        assert!(summary.contains("objetivo real de la tarea"));
        assert!(!summary.contains("resumen anterior"));
    }

    #[test]
    fn reglas_y_skills_se_pueden_desactivar_por_separado() {
        let dir = std::env::temp_dir().join(format!("kitsune-rules-filter-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(dir.join(".kitsune").join("skills").join("revision"));
        let _ = std::fs::write(dir.join("AGENTS.md"), "Regla de prueba: usa tabs.");
        let _ = std::fs::write(
            dir.join(".kitsune")
                .join("skills")
                .join("revision")
                .join("SKILL.md"),
            "---\nname: revision\ndescription: Revisa diffs\nwhen_to_use: Al revisar cambios\n---\n# Skill revision\nCuerpo completo de revision.\n",
        );
        let only_agents = load_workspace_rules_filtered(&dir, true, false);
        assert!(only_agents.contains("Regla de prueba"));
        assert!(!only_agents.contains("Skill revision"));
        let only_skills = load_workspace_rules_filtered(&dir, false, true);
        assert!(only_skills.contains("Skill revision"));
        assert!(!only_skills.contains("Regla de prueba"));
        assert!(load_workspace_rules_filtered(&dir, false, false).is_empty());
        let mut ctx = ContextManager::new(dir.clone(), 128_000);
        ctx.set_state_dir(dir.join("state"));
        ctx.set_rule_sources(false, false);
        assert!(!ctx.project_context.contains("Regla de prueba"));
        assert!(
            ctx.project_context
                .contains("(sin skills activas en el workspace)")
        );
        assert!(ctx.skills_catalog.is_empty());
        ctx.set_rule_sources(true, true);
        assert!(ctx.project_context.contains("Regla de prueba"));
        // Las skills se inyectan como índice (sin el cuerpo completo).
        assert!(ctx.project_context.contains("# Habilidades (skills)"));
        assert!(ctx.project_context.contains("revision"));
        assert!(!ctx.project_context.contains("Cuerpo completo de revision."));
        assert!(ctx.skills_catalog.iter().any(|m| m.name == "revision"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reglas_y_skills_se_cuentan_por_separado_y_repo_map_se_resetea() {
        let dir = std::env::temp_dir().join(format!(
            "kitsune-context-breakdown-rules-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(dir.join(".kitsune").join("skills").join("revision"));
        let _ = std::fs::write(
            dir.join("AGENTS.md"),
            "Regla de prueba: usa tabs y verifica con blood_verify.",
        );
        let _ = std::fs::write(
            dir.join(".kitsune")
                .join("skills")
                .join("revision")
                .join("SKILL.md"),
            "---\nname: revision\ndescription: Revisa diffs con cuidado\nwhen_to_use: Antes de cerrar cambios\n---\n# Skill revision\nCuerpo completo que solo debe cargarse bajo demanda.",
        );
        let mut ctx = ContextManager::new(dir.clone(), 128_000);
        ctx.set_state_dir(dir.join("state"));
        ctx.load_rules();
        assert!(ctx.rules_tokens > 0, "debe contar tokens de reglas");
        assert!(
            ctx.skills_tokens > 0,
            "debe contar tokens del índice de skills"
        );
        assert!(ctx.project_context.contains("Regla de prueba"));
        assert!(ctx.project_context.contains("# Habilidades (skills)"));
        assert!(ctx.project_context.contains("revision"));
        assert!(
            !ctx.project_context
                .contains("Cuerpo completo que solo debe cargarse bajo demanda."),
            "load_rules no debe inyectar el cuerpo de las skills"
        );
        assert!(ctx.skills_catalog.iter().any(|m| m.name == "revision"));
        assert_eq!(ctx.repo_map_tokens, 0);

        // La salida combinada (legacy) conserva reglas primero y skills después.
        let (rules, skills) = load_workspace_rules_parts_filtered(&dir, true, true);
        assert!(rules.contains("Regla de prueba"));
        assert!(!rules.contains("Skill revision"));
        assert!(skills.contains("Skill revision"));
        assert!(!skills.contains("Regla de prueba"));
        let combined = load_workspace_rules_filtered(&dir, true, true);
        let rules_pos = combined.find("Regla de prueba");
        let skills_pos = combined.find("Skill revision");
        assert!(rules_pos.is_some() && skills_pos.is_some());
        assert!(rules_pos < skills_pos);
        assert_eq!(ctx.rules_tokens, estimate_tokens(&rules));
        assert_eq!(
            ctx.skills_tokens,
            estimate_tokens(&ctx.skills_block),
            "skills_tokens debe medir el índice + instrucción, no el cuerpo completo"
        );

        // set_repo_map contabiliza el texto recortado añadido y load_rules lo resetea.
        let map = "archivo.rs\n".repeat(2000);
        ctx.set_repo_map(&map);
        let clipped: String = map.trim().chars().take(7000).collect();
        assert_eq!(ctx.repo_map_tokens, estimate_tokens(&clipped));
        assert!(
            ctx.project_context
                .contains("# Mapa del repositorio (blood map)")
        );
        ctx.load_rules();
        assert_eq!(
            ctx.repo_map_tokens, 0,
            "load_rules reconstruye project_context sin el mapa"
        );
        assert!(!ctx.project_context.contains("# Mapa del repositorio"));
        // Un mapa vacío no altera la contabilidad.
        ctx.set_repo_map("   ");
        assert_eq!(ctx.repo_map_tokens, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn breakdown_clasifica_herramientas_y_total_es_la_suma() {
        let mut ctx = ContextManager::new(PathBuf::from("."), 64_000);
        ctx.rules_tokens = 120;
        ctx.skills_tokens = 45;
        ctx.memory_tokens = 15;
        ctx.repo_map_tokens = 30;
        let sub = Message::tool_named("s1", "spawn_subagent", "resumen del sub-agente");
        let sh1 = Message::tool_named("c1", "exec_shell", "$ cargo test\nok");
        let sh2 = Message::tool_named("c2", "blood_verify", "verificación en verde");
        let sh3 = Message::tool_named("c3", "blood_run", "salida del programa");
        let f1 = Message::tool_named("c4", "read_file", "contenido del archivo");
        let f2 = Message::tool_named("c5", "edit_file", "editado");
        let f3 = Message::tool_named("c6", "write_file", "escrito");
        let f4 = Message::tool_named("c7", "blood_grep", "coincidencias");
        let f5 = Message::tool_named("c8", "desconocida", "salida rara");
        assert!(Message::user("u").tool_name.is_none());
        assert!(Message::assistant("a", None, vec![]).tool_name.is_none());
        assert!(Message::tool("t", "x").tool_name.is_none());
        assert_eq!(sub.tool_name.as_deref(), Some("spawn_subagent"));

        ctx.messages = vec![
            Message::user("objetivo del usuario"),
            Message::assistant(
                "pensando...",
                Some("razonamiento interno de prueba".to_string()),
                vec![],
            ),
            sub.clone(),
            sh1.clone(),
            sh2.clone(),
            sh3.clone(),
            f1.clone(),
            f2.clone(),
            f3.clone(),
            f4.clone(),
            f5.clone(),
        ];
        let b = ctx.breakdown(500, 25);
        let tok = |m: &Message| m.estimated_tokens() as u64;
        assert_eq!(
            b.system_tokens,
            estimate_tokens(&ctx.system_base) as u64 + 25
        );
        assert_eq!(b.rules_tokens, 120);
        assert_eq!(b.skills_tokens, 45);
        assert_eq!(b.memory_tokens, 15);
        assert_eq!(b.repo_map_tokens, 30);
        assert_eq!(b.tool_catalog_tokens, 500);
        assert_eq!(b.mcp_tokens, 0);
        // MCP suma aparte del catálogo base, sin duplicarse en total_tokens.
        ctx.set_mcp_tokens(120);
        let b_mcp = ctx.breakdown(500, 25);
        assert_eq!(b_mcp.mcp_tokens, 120);
        assert_eq!(b_mcp.total_tokens, b.total_tokens + 120);
        assert_eq!(b_mcp.config_total(), b.config_total() + 120);
        let base_est = estimate_tokens(&ctx.system_base)
            + estimate_tokens(&ctx.project_context)
            + 500
            + 120
            + 16
            + ctx
                .messages
                .iter()
                .map(Message::estimated_tokens)
                .sum::<usize>();
        assert_eq!(ctx.estimate_all(500), base_est);
        ctx.set_mcp_tokens(0);
        assert_eq!(ctx.breakdown(500, 25).mcp_tokens, 0);
        assert_eq!(b.images_tokens, 0);
        assert_eq!(b.subagents_tokens, tok(&sub));
        assert_eq!(b.shell_tokens, tok(&sh1) + tok(&sh2) + tok(&sh3));
        assert_eq!(
            b.files_tokens,
            tok(&f1) + tok(&f2) + tok(&f3) + tok(&f4) + tok(&f5)
        );
        assert_eq!(
            b.messages_tokens,
            ctx.messages[0].estimated_tokens() as u64 + ctx.messages[1].estimated_tokens() as u64
        );
        assert_eq!(
            b.thinking_tokens,
            estimate_tokens("razonamiento interno de prueba") as u64
        );
        // `thinking_tokens` es informativo (reasoning no se envía al proveedor)
        // y por tanto NO forma parte de `total_tokens`.
        let sum = b.files_tokens
            + b.subagents_tokens
            + b.shell_tokens
            + b.images_tokens
            + b.messages_tokens
            + b.tool_catalog_tokens
            + b.rules_tokens
            + b.skills_tokens
            + b.memory_tokens
            + b.system_tokens
            + b.repo_map_tokens
            + b.mcp_tokens;
        assert_eq!(
            b.total_tokens, sum,
            "total_tokens debe ser la suma de lo realmente enviado (sin reasoning)"
        );
        assert!(b.thinking_tokens > 0);
        assert_eq!(
            b.config_total(),
            b.tool_catalog_tokens
                + b.rules_tokens
                + b.skills_tokens
                + b.memory_tokens
                + b.system_tokens
                + b.repo_map_tokens
                + b.mcp_tokens,
            "la memoria persistente forma parte de la configuración fija"
        );
        assert_eq!(b.window_tokens, 64_000);
        assert!(b.files_tokens > 0 && b.subagents_tokens > 0 && b.shell_tokens > 0);
        assert!(b.thinking_tokens > 0 && b.messages_tokens > 0);
    }

    #[test]
    fn breakdown_sin_tool_name_usa_el_contenido() {
        let mut ctx = ContextManager::new(PathBuf::from("."), 32_000);
        ctx.messages = vec![
            Message::tool("a", "spawn_subagent informe del subagente"),
            Message::tool("b", "exec_shell: cargo check"),
            Message::tool("c", "resultado desconocido sin nombre"),
        ];
        let b = ctx.breakdown(0, 0);
        assert_eq!(
            b.subagents_tokens,
            ctx.messages[0].estimated_tokens() as u64
        );
        assert_eq!(b.shell_tokens, ctx.messages[1].estimated_tokens() as u64);
        assert_eq!(b.files_tokens, ctx.messages[2].estimated_tokens() as u64);
        assert_eq!(b.window_tokens, 32_000);
    }

    #[test]
    fn memoria_persistente_y_skills_bajo_demanda_en_contexto_y_breakdown() {
        let dir =
            std::env::temp_dir().join(format!("kitsune-context-memory-{}", std::process::id()));
        let state = dir.join("state");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(dir.join(".kitsune").join("skills").join("revision"));
        let _ = std::fs::create_dir_all(&state);
        let _ = std::fs::write(
            dir.join("AGENTS.md"),
            "Regla de prueba: usa tabs y verifica con blood_verify.",
        );
        let _ = std::fs::write(
            dir.join(".kitsune")
                .join("skills")
                .join("revision")
                .join("SKILL.md"),
            "---\nname: revision\ndescription: Revisa diffs con cuidado\nwhen_to_use: Antes de cerrar cambios\n---\n# Skill revision\nCuerpo completo de la skill.",
        );
        let item = crate::memory::add_memory(
            &dir,
            &state,
            "proyecto",
            "Usar tabs en Rust para este proyecto.",
            "test",
        )
        .expect("recuerdo de prueba");

        let mut ctx = ContextManager::new(dir.clone(), 128_000);
        ctx.set_state_dir(state.clone());
        ctx.load_rules();
        assert!(ctx.rules_tokens > 0);
        assert!(
            ctx.skills_tokens > 0,
            "el índice de skills debe contar tokens"
        );
        assert!(!ctx.project_context.contains("Cuerpo completo de la skill."));
        assert!(ctx.project_context.contains("# Habilidades (skills)"));
        assert!(ctx.project_context.contains("revision"));
        assert!(ctx.memory_tokens > 0, "la memoria debe contar tokens");
        assert!(ctx.project_context.contains("# Memoria persistente"));
        assert!(
            ctx.project_context
                .contains("Usar tabs en Rust para este proyecto.")
        );

        let b = ctx.breakdown(100, 0);
        assert_eq!(b.memory_tokens, ctx.memory_tokens as u64);
        assert!(b.config_total() >= b.memory_tokens);
        assert_eq!(b.total_tokens, b.used_total() + b.config_total());
        assert_eq!(
            ctx.estimate_all(100),
            estimate_tokens(&ctx.system_base) + estimate_tokens(&ctx.project_context) + 100 + 16,
            "la memoria no debe duplicarse fuera de project_context"
        );

        // refresh_memory_block conserva reglas, skills y mapa del repositorio.
        ctx.set_repo_map("mapa.rs\nlinea\n");
        assert!(crate::memory::forget_by_id(&dir, &state, &item.id).expect("forget"));
        ctx.refresh_memory_block();
        assert_eq!(ctx.memory_tokens, estimate_tokens(&ctx.memory_block));
        assert!(ctx.project_context.contains("Regla de prueba"));
        assert!(ctx.project_context.contains("# Habilidades (skills)"));
        assert!(ctx.project_context.contains("revision"));
        assert!(
            ctx.project_context
                .contains("# Mapa del repositorio (blood map)")
        );
        assert!(
            !ctx.project_context
                .contains("Usar tabs en Rust para este proyecto.")
        );
        assert_eq!(ctx.repo_map_tokens, estimate_tokens("mapa.rs\nlinea"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn razonamiento_no_cuenta_como_tokens_de_prompt() {
        let mut ctx = ContextManager::new(PathBuf::from("."), 64_000);
        ctx.messages = vec![
            Message::user("objetivo"),
            Message::assistant("respuesta visible", None, vec![]),
        ];
        let base_est = ctx.estimate_all(500);
        let base_total = ctx.breakdown(500, 0).total_tokens;
        let reasoning = "razonamiento privado muy largo ".repeat(400);
        ctx.messages[1].reasoning = Some(reasoning.clone());
        assert_eq!(
            ctx.estimate_all(500),
            base_est,
            "reasoning no debe alterar estimate_all ni los umbrales"
        );
        let b = ctx.breakdown(500, 0);
        assert_eq!(
            b.total_tokens, base_total,
            "reasoning no debe sumarse al total de prompt enviado"
        );
        assert_eq!(b.thinking_tokens, estimate_tokens(&reasoning) as u64);
        assert!(b.thinking_tokens > 0);
    }

    #[test]
    fn memoria_diferida_se_refresca_al_iniciar_el_siguiente_turno() {
        let dir = std::env::temp_dir().join(format!(
            "kitsune-context-memory-dirty-{}",
            std::process::id()
        ));
        let state = dir.join("state");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&state);
        let mut ctx = ContextManager::new(dir.clone(), 128_000);
        ctx.set_state_dir(state.clone());
        ctx.load_rules();
        assert!(!ctx.project_context.contains("Hecho nuevo diferido."));
        let item =
            crate::memory::add_memory(&dir, &state, "proyecto", "Hecho nuevo diferido.", "test")
                .expect("recuerdo de prueba");
        // Cambio en disco sin marcar: el prefijo estable sigue intacto.
        ctx.refresh_memory_if_dirty();
        assert!(!ctx.project_context.contains("Hecho nuevo diferido."));
        assert!(!ctx.memory_dirty);
        // Marcado mid-turn: no se reconstruye hasta el siguiente refresco.
        ctx.mark_memory_dirty();
        assert!(ctx.memory_dirty);
        assert!(!ctx.project_context.contains("Hecho nuevo diferido."));
        ctx.refresh_memory_if_dirty();
        assert!(ctx.project_context.contains("Hecho nuevo diferido."));
        assert!(!ctx.memory_dirty);
        let before = ctx.memory_tokens;
        ctx.refresh_memory_if_dirty();
        assert_eq!(ctx.memory_tokens, before);
        let _ = crate::memory::forget_by_id(&dir, &state, &item.id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn poda_etiqueta_herramienta_y_protege_la_salida_mas_reciente() {
        let mut ctx = ContextManager::new(PathBuf::from("."), 128_000);
        let big = "linea de salida\n".repeat(300);
        ctx.messages = vec![
            Message::assistant(
                "",
                None,
                vec![ToolCall {
                    id: "c0".into(),
                    name: "read_file".into(),
                    arguments: "{\"path\":\"src/lib.rs\"}".into(),
                }],
            ),
            Message::tool_named("c0", "read_file", big.clone()),
            Message::assistant(
                "",
                None,
                vec![ToolCall {
                    id: "c1".into(),
                    name: "edit_file".into(),
                    arguments: "{\"path\":\"src/otro.rs\"}".into(),
                }],
            ),
            Message::tool_named("c1", "edit_file", big.clone()),
        ];
        for i in 0..6 {
            ctx.messages.push(Message::user(format!("seguimiento {i}")));
        }
        let saved = ctx.prune_old_tool_outputs();
        assert!(saved > 0);
        assert!(
            ctx.messages[1].content.contains("read_file")
                && ctx.messages[1].content.contains("src/lib.rs"),
            "el placeholder debe incluir herramienta y ruta: {}",
            ctx.messages[1].content
        );
        assert_eq!(
            ctx.messages[3].content, big,
            "la salida de herramienta más reciente no debe podarse"
        );
        assert_eq!(ctx.prune_old_tool_outputs(), 0);
    }

    #[test]
    fn adjuntos_multimodales_construyen_data_url_y_cuentan_tokens() {
        let image = Attachment {
            kind: AttachmentKind::Image,
            name: "foto.png".into(),
            mime: "image/png".into(),
            data_base64: "iVBORw0KGgo=".into(),
            size_bytes: 8,
            path: Some("C:\\tmp\\foto.png".into()),
        };
        let video = Attachment {
            kind: AttachmentKind::Video,
            name: "clip.mp4".into(),
            mime: "video/mp4".into(),
            data_base64: "AAAA".into(),
            size_bytes: 3,
            path: None,
        };
        assert!(image.is_image() && !image.is_video());
        assert!(video.is_video() && !video.is_image());
        assert_eq!(image.data_url(), "data:image/png;base64,iVBORw0KGgo=");
        assert_eq!(video.data_url(), "data:video/mp4;base64,AAAA");

        let plain = Message::user("mira");
        let with_image = Message::user_with_attachments("mira", vec![image]);
        let without_attachments = Message::user_with_attachments("mira", vec![]);
        assert!(plain.attachments.is_empty());
        assert!(without_attachments.attachments.is_empty());
        assert_eq!(
            with_image.estimated_tokens(),
            plain.estimated_tokens() + IMAGE_ATTACHMENT_TOKENS
        );

        let image2 = Attachment {
            kind: AttachmentKind::Image,
            name: "foto.png".into(),
            mime: "image/png".into(),
            data_base64: "iVBORw0KGgo=".into(),
            size_bytes: 8,
            path: None,
        };
        let video2 = Attachment {
            kind: AttachmentKind::Video,
            name: "clip.mp4".into(),
            mime: "video/mp4".into(),
            data_base64: "AAAA".into(),
            size_bytes: 3,
            path: None,
        };
        let mixed = Message::user_with_attachments("mira", vec![image2, video2]);
        assert_eq!(
            mixed.estimated_tokens(),
            plain.estimated_tokens() + IMAGE_ATTACHMENT_TOKENS + VIDEO_ATTACHMENT_TOKENS
        );
        // Los adjuntos también se descuentan al compactar vía estimated_tokens.
        let mut ctx = ContextManager::new(PathBuf::from("."), 64_000);
        ctx.messages = vec![mixed];
        assert!(ctx.estimate_all(0) >= IMAGE_ATTACHMENT_TOKENS + VIDEO_ATTACHMENT_TOKENS);
    }
}
