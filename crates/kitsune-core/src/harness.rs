//! Esencia del harness Kitsune: protocolo de ingeniería, contrato de
//! atención/evidencia y adaptación del prompt al perfil del modelo activo.
//!
//! El objetivo es sacar el máximo partido de cualquier modelo (Claude, GPT,
//! DeepSeek, Gemini, Nemotron/NIM, locales…) sin acoplar el harness a uno solo.
//! El bloque se inyecta en el prompt de sistema entre marcadores estables para
//! poder refrescarlo en caliente al cambiar de modelo sin invalidar el prefijo.

use serde::{Deserialize, Serialize};

pub const HARNESS_START: &str = "<kitsune-harness>";
pub const HARNESS_END: &str = "</kitsune-harness>";

/// Comportamiento de trabajo elegido por el usuario para el agente
/// (Ajustes → Permisos → «Comportamiento del agente», o variable de entorno
/// `KITSUNE_AGENT_BEHAVIOR`). Cambia el estilo de respuesta, el nivel de
/// exploración y la iniciativa para decidir, sin tocar permisos ni
/// salvaguardas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AgentBehavior {
    #[default]
    Balanced,
    Concise,
    Thorough,
    Autonomous,
}

impl AgentBehavior {
    pub const ALL: [Self; 4] = [
        Self::Balanced,
        Self::Concise,
        Self::Thorough,
        Self::Autonomous,
    ];

    /// Acepta el id canónico y alias en español o inglés.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw
            .trim()
            .to_ascii_lowercase()
            .replace(['-', ' '], "_")
            .as_str()
        {
            "balanced" | "equilibrado" | "default" | "normal" => Some(Self::Balanced),
            "concise" | "conciso" | "brief" | "breve" | "fast" | "rapido" | "rápido" => {
                Some(Self::Concise)
            }
            "thorough" | "exhaustivo" | "cuidadoso" | "careful" | "deep" => Some(Self::Thorough),
            "autonomous" | "autonomo" | "autónomo" | "autonomy" | "independent" => {
                Some(Self::Autonomous)
            }
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Balanced => "balanced",
            Self::Concise => "concise",
            Self::Thorough => "thorough",
            Self::Autonomous => "autonomous",
        }
    }

    pub fn label_es(self) -> &'static str {
        match self {
            Self::Balanced => "Equilibrado",
            Self::Concise => "Conciso",
            Self::Thorough => "Exhaustivo",
            Self::Autonomous => "Autónomo",
        }
    }

    /// Descripción corta para Ajustes y documentación.
    pub fn description_es(self) -> &'static str {
        match self {
            Self::Balanced => {
                "Directo y preciso: equilibra exploración, cambios y verificación. Recomendado."
            }
            Self::Concise => {
                "Respuestas breves y mínimos pasos: ideal para dudas rápidas o modelos frugales."
            }
            Self::Thorough => {
                "Planifica, explora a fondo y verifica con calma; ideal para refactors delicados."
            }
            Self::Autonomous => {
                "Toma iniciativa y encadena pasos sin preguntar salvo bloqueo real; respeta permisos."
            }
        }
    }

    /// Instrucción concreta que se inyecta en el bloque del harness.
    pub fn guidance(self) -> &'static str {
        match self {
            Self::Balanced => {
                "Equilibra exploración y acción: lee lo justo antes de editar, verifica con evidencia y responde con claridad y sin relleno. Si el objetivo es ambiguo o falta un dato clave, pregunta con `question` antes de improvisar."
            }
            Self::Concise => {
                "Sé breve y frugal: respuestas cortas, mínimos pasos y lecturas acotadas; evita explicar lo obvio y no amplíes el alcance sin pedirlo."
            }
            Self::Thorough => {
                "Sé minucioso: planifica antes de tocar código, revisa casos límite, lee el contexto suficiente, verifica con la escalera de checks y documenta riesgos o supuestos."
            }
            Self::Autonomous => {
                "Actúa con iniciativa: resuelve lo que puedas con herramientas sin pedir confirmaciones innecesarias, encadena pasos y cierra con evidencia; usa `question` solo ante una decisión bloqueante o ambigua. Respeta siempre los permisos y salvaguardas."
            }
        }
    }

    /// Override explícito por entorno (`KITSUNE_AGENT_BEHAVIOR`), si existe.
    pub fn env_override() -> Option<Self> {
        std::env::var("KITSUNE_AGENT_BEHAVIOR")
            .ok()
            .and_then(|raw| Self::parse(&raw))
    }

    /// Resuelve el comportamiento efectivo: entorno con prioridad sobre ajuste.
    pub fn resolve_with(self, override_behavior: Option<Self>) -> Self {
        override_behavior.unwrap_or(self)
    }

    /// Como `resolve_with`, leyendo `KITSUNE_AGENT_BEHAVIOR`.
    pub fn resolve(self) -> Self {
        self.resolve_with(Self::env_override())
    }
}

/// Familia del modelo activo, usada para afinar las instrucciones del harness.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelFamily {
    Claude,
    OpenAi,
    DeepSeek,
    Gemini,
    Nemotron,
    Local,
    Generic,
}

impl ModelFamily {
    /// Detecta la familia a partir del proveedor y del identificador de modelo.
    pub fn detect(provider: &str, model: &str) -> Self {
        let provider_lower = provider.trim().to_ascii_lowercase();
        let model_lower = model.trim().to_ascii_lowercase();
        let haystack = format!("{provider_lower} {model_lower}");
        if haystack.contains("claude") || haystack.contains("anthropic") {
            Self::Claude
        } else if haystack.contains("deepseek") {
            Self::DeepSeek
        } else if haystack.contains("gemini") || haystack.contains("google") {
            Self::Gemini
        } else if provider_lower == "nim"
            || provider_lower == "nvidia"
            || haystack.contains("nemotron")
            || haystack.contains("nvidia")
        {
            Self::Nemotron
        } else if haystack.contains("gpt")
            || haystack.contains("openai")
            || haystack.contains(" o1")
            || haystack.contains(" o3")
            || haystack.contains(" o4")
            || haystack.starts_with("o1")
            || haystack.starts_with("o3")
            || haystack.starts_with("o4")
        {
            Self::OpenAi
        } else if haystack.contains("echo") || haystack.contains("local") {
            Self::Local
        } else {
            Self::Generic
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Claude => "Claude (Anthropic)",
            Self::OpenAi => "OpenAI / GPT",
            Self::DeepSeek => "DeepSeek",
            Self::Gemini => "Gemini",
            Self::Nemotron => "NVIDIA NIM / Nemotron",
            Self::Local => "Local (eco)",
            Self::Generic => "Modelo genérico",
        }
    }

    /// Ajuste breve y accionable según la familia del modelo.
    pub fn adaptation(self) -> &'static str {
        match self {
            Self::Claude => {
                "Aprovecha el razonamiento estructurado y lanza tool calls independientes en el mismo turno; planifica breve antes de cambios amplios y verifica antes de cerrar."
            }
            Self::OpenAi => {
                "Sé explícito con el criterio de aceptación, valida los argumentos JSON antes de invocar herramientas y evita rellenos entre pasos."
            }
            Self::DeepSeek => {
                "Piensa el plan antes de editar; evita bucles de reintentos y, si una herramienta falla dos veces, cambia de estrategia o pide una decisión concreta."
            }
            Self::Gemini => {
                "Sé conciso y frugal con tokens; evita repetir archivos completos y resume las salidas largas antes de actuar."
            }
            Self::Nemotron => {
                "Trabaja un objetivo claro por paso, con instrucciones directas y confirmando supuestos con herramientas en lugar de suposiciones largas."
            }
            Self::Local => {
                "Modo local sin modelo real: responde breve y no inventes resultados de herramientas."
            }
            Self::Generic => {
                "Usa instrucciones explícitas y verificables; si el modelo es pequeño, divide la tarea en pasos cortos con tools."
            }
        }
    }
}

const PROTOCOL_HEAD: &str = "Protocolo Kitsune (harness):
- Eres un ingeniero senior: directo, en español, sin adulación ni relleno. Cada token cuenta.
- Contrato de atención: actúa cuando se te pide; no preguntes lo que puedes descubrir leyendo el repositorio. Si falta un dato imprescindible o el objetivo es ambiguo (qué construir, alcance, credenciales, elegir entre alternativas con impacto), usa `question` con una sola pregunta concreta y espera la respuesta en lugar de adivinar o entrar en bucles de prueba y error.
- Contrato de evidencia: no declares «hecho» sin comprobarlo. Tras editar, ejecuta la verificación relevante (tests/check/build/lint) y reporta fallos con su error real. Separa hechos de hipótesis.
";

const PROTOCOL_POD_LINE: &str = "- Ciclo POD (ODD + TDD): si el objetivo implica cambios, declara el contrato con `pod` (acción `plan`: nivel, DoD y checks) antes de editar y ciérralo con `pod` (acción `check`) ejecutando la escalera real de checks; un `pod check` en verde es la evidencia de cierre. Los checks también pueden ir con `shell`.\n";

const PROTOCOL_TAIL: &str = "- Contexto en capas: respeta las instrucciones del proyecto, skills y memoria curada. Guarda hechos duraderos con `memory`; usa `todo` si el plan tiene más de dos pasos; delega exploración paralela con `subagent`/`orchestrate`.
- Economía de contexto: pide rangos y filtros en vez de volcar archivos completos; no repitas salidas; prefiere las herramientas nativas (`list_dir`, `read`, `bgrep`, `bfd`, `blood_run`, `blood_test`) sobre `shell`.
- Reutilización antes que duplicación: en código y UI, extiende lo existente (tokens, componentes, helpers) en lugar de crear variantes paralelas; una sola fuente de verdad por control o dato.
- Cierre útil: resume qué cambió, qué evidencia lo respalda y qué queda pendiente o bloqueado. Sin volcar diffs completos si ya están en las herramientas; máximo unas pocas viñetas.";

/// Protocolo transversal de Kitsune (independiente del proveedor), con el
/// ciclo POD incluido.
pub fn core_protocol() -> String {
    core_protocol_with_pod(true)
}

/// Protocolo transversal; con `pod = false` omite la línea del ciclo POD para
/// que el modelo no intente invocar una herramienta desactivada.
pub fn core_protocol_with_pod(pod: bool) -> String {
    if pod {
        format!("{PROTOCOL_HEAD}{PROTOCOL_POD_LINE}{PROTOCOL_TAIL}")
    } else {
        format!("{PROTOCOL_HEAD}{PROTOCOL_TAIL}")
    }
}

/// Bloque completo del harness para un proveedor/modelo concretos (con POD).
pub fn harness_prompt(provider: &str, model: &str) -> String {
    harness_prompt_with_pod(provider, model, true)
}

/// Bloque completo del harness con el ciclo POD activado o desactivado
/// (comportamiento por defecto: Equilibrado).
pub fn harness_prompt_with_pod(provider: &str, model: &str, pod: bool) -> String {
    harness_prompt_with_options(provider, model, pod, AgentBehavior::Balanced)
}

/// Bloque completo del harness con POD y comportamiento elegidos por el usuario.
pub fn harness_prompt_with_options(
    provider: &str,
    model: &str,
    pod: bool,
    behavior: AgentBehavior,
) -> String {
    let family = ModelFamily::detect(provider, model);
    format!(
        "{HARNESS_START}\n{}\nPerfil activo: {} · {model}.\nAjuste del modelo: {}\nComportamiento elegido por el usuario ({}): {}\n{HARNESS_END}",
        core_protocol_with_pod(pod),
        family.label(),
        family.adaptation(),
        behavior.label_es(),
        behavior.guidance()
    )
}

/// Inserta o refresca el bloque del harness dentro de un prompt de sistema
/// (con POD activo y comportamiento Equilibrado).
pub fn ensure_harness_block(system: &mut String, provider: &str, model: &str) {
    ensure_harness_block_with_options(system, provider, model, true, AgentBehavior::Balanced);
}

/// Inserta o refresca el bloque del harness respetando el interruptor POD
/// (comportamiento Equilibrado).
pub fn ensure_harness_block_with_pod(system: &mut String, provider: &str, model: &str, pod: bool) {
    ensure_harness_block_with_options(system, provider, model, pod, AgentBehavior::Balanced);
}

/// Inserta o refresca el bloque del harness respetando POD y comportamiento.
pub fn ensure_harness_block_with_options(
    system: &mut String,
    provider: &str,
    model: &str,
    pod: bool,
    behavior: AgentBehavior,
) {
    let block = harness_prompt_with_options(provider, model, pod, behavior);
    if let Some(start) = system.find(HARNESS_START) {
        let after_start = start + HARNESS_START.len();
        let end = system[after_start..]
            .find(HARNESS_END)
            .map(|offset| after_start + offset + HARNESS_END.len());
        match end {
            Some(end) => {
                if system.get(start..end) != Some(block.as_str()) {
                    system.replace_range(start..end, &block);
                }
                // Elimina bloques duplicados que hubieran quedado tras el primero.
                let search_from = start + block.len();
                while let Some(offset) = system[search_from..].find(HARNESS_START) {
                    let duplicate_start = search_from + offset;
                    let duplicate_after = duplicate_start + HARNESS_START.len();
                    let duplicate_end = system[duplicate_after..]
                        .find(HARNESS_END)
                        .map(|offset| duplicate_after + offset + HARNESS_END.len())
                        .unwrap_or(system.len());
                    system.replace_range(duplicate_start..duplicate_end, "");
                }
                return;
            }
            None => {
                let before = system[..start].to_string();
                system.clear();
                system.push_str(&before);
            }
        }
    }
    // Elimina marcadores de cierre huérfanos antes de añadir el bloque limpio.
    while let Some(end) = system.find(HARNESS_END) {
        system.replace_range(end..end + HARNESS_END.len(), "");
    }
    let trimmed_len = system.trim_end().len();
    system.truncate(trimmed_len);
    if !system.is_empty() {
        system.push_str("\n\n");
    }
    system.push_str(&block);
}

/// Estado vivo del workspace que se inyecta de forma efímera antes de cada
/// llamada al LLM (no se persiste en el historial visible).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LiveContext {
    pub workspace: String,
    pub mode: String,
    pub active_model: String,
    pub open_files: Vec<String>,
    pub skills: Vec<String>,
    pub diagnostics: Vec<String>,
    /// Contrato POD orientativo del turno (nivel, DoD y checks sugeridos).
    pub pod: String,
}

impl LiveContext {
    pub fn is_empty(&self) -> bool {
        self.workspace.trim().is_empty()
            && self.mode.trim().is_empty()
            && self.active_model.trim().is_empty()
            && self.open_files.is_empty()
            && self.skills.is_empty()
            && self.diagnostics.is_empty()
            && self.pod.trim().is_empty()
    }
}

fn compact_list(items: &[String], max_items: usize, max_chars: usize) -> String {
    let cleaned: Vec<&str> = items
        .iter()
        .map(|item| item.trim())
        .filter(|item| !item.is_empty())
        .collect();
    let mut parts: Vec<String> = cleaned
        .iter()
        .take(max_items)
        .map(|item| {
            if item.chars().count() > max_chars {
                let mut short: String = item.chars().take(max_chars).collect();
                short.push('…');
                short
            } else {
                (*item).to_string()
            }
        })
        .collect();
    if cleaned.len() > max_items {
        parts.push(format!("+{} más", cleaned.len() - max_items));
    }
    parts.join(", ")
}

/// Genera el bloque `<system-reminder>` compacto con el estado real del
/// workspace. Si no hay información, devuelve cadena vacía.
pub fn system_reminder(context: &LiveContext) -> String {
    if context.is_empty() {
        return String::new();
    }
    let mut lines: Vec<String> = vec!["<system-reminder>".to_string()];
    lines.push("Estado vivo de Kitsune (contexto interno, no visible al usuario):".to_string());
    if !context.workspace.trim().is_empty() {
        lines.push(format!("- Workspace: {}", context.workspace.trim()));
    }
    if !context.mode.trim().is_empty() {
        lines.push(format!("- Modo activo: {}", context.mode.trim()));
    }
    if !context.active_model.trim().is_empty() {
        lines.push(format!("- Modelo activo: {}", context.active_model.trim()));
    }
    if !context.open_files.is_empty() {
        lines.push(format!(
            "- Archivos abiertos en pestañas: {}",
            compact_list(&context.open_files, 12, 120)
        ));
    }
    if !context.skills.is_empty() {
        lines.push(format!(
            "- Skills activas: {}",
            compact_list(&context.skills, 12, 80)
        ));
    }
    if !context.diagnostics.is_empty() {
        lines.push(format!(
            "- Últimos errores de compilación/LSP: {}",
            compact_list(&context.diagnostics, 6, 160)
        ));
    }
    if !context.pod.trim().is_empty() {
        lines.push(format!("- POD del turno: {}", context.pod.trim()));
    }
    lines.push("</system-reminder>".to_string());
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detecta_familias_de_modelo() {
        assert_eq!(
            ModelFamily::detect("anthropic", "claude-sonnet-4"),
            ModelFamily::Claude
        );
        assert_eq!(
            ModelFamily::detect("openai", "gpt-4o-mini"),
            ModelFamily::OpenAi
        );
        assert_eq!(
            ModelFamily::detect("nvidia", "nvidia/nemotron-3.5"),
            ModelFamily::Nemotron
        );
        assert_eq!(
            ModelFamily::detect("kilo", "deepseek-v3"),
            ModelFamily::DeepSeek
        );
        assert_eq!(
            ModelFamily::detect("openai", "gemini-2.5-flash"),
            ModelFamily::Gemini
        );
        assert_eq!(ModelFamily::detect("local", "echo"), ModelFamily::Local);
        assert_eq!(
            ModelFamily::detect("custom", "modelo-raro"),
            ModelFamily::Generic
        );
    }

    #[test]
    fn prompt_incluye_protocolo_y_ajuste_del_modelo() {
        let claude = harness_prompt("anthropic", "claude-sonnet-4-20250514");
        assert!(claude.starts_with(HARNESS_START));
        assert!(claude.ends_with(HARNESS_END));
        assert!(claude.contains("Contrato de evidencia"));
        assert!(claude.contains("Contrato de atención"));
        assert!(claude.contains("Claude (Anthropic)"));
        assert!(claude.contains("tool calls independientes"));
        let nim = harness_prompt("nvidia", "nvidia/nemotron-3.5-lightning-30b-a3b");
        assert!(nim.contains("NVIDIA NIM / Nemotron"));
        assert_ne!(claude, nim);
    }

    #[test]
    fn comportamiento_del_agente_se_parsea_y_guia_el_prompt() {
        assert_eq!(
            AgentBehavior::parse("equilibrado"),
            Some(AgentBehavior::Balanced)
        );
        assert_eq!(
            AgentBehavior::parse("CONCISO"),
            Some(AgentBehavior::Concise)
        );
        assert_eq!(AgentBehavior::parse("fast"), Some(AgentBehavior::Concise));
        assert_eq!(
            AgentBehavior::parse("thorough"),
            Some(AgentBehavior::Thorough)
        );
        assert_eq!(
            AgentBehavior::parse("autónomo"),
            Some(AgentBehavior::Autonomous)
        );
        assert_eq!(AgentBehavior::parse("otro"), None);
        for behavior in AgentBehavior::ALL {
            assert_eq!(AgentBehavior::parse(behavior.as_str()), Some(behavior));
            let prompt = harness_prompt_with_options("openai", "gpt-4o-mini", true, behavior);
            assert!(prompt.contains(behavior.label_es()));
            assert!(prompt.contains(behavior.guidance()));
        }
        assert_eq!(
            AgentBehavior::Balanced.resolve_with(Some(AgentBehavior::Concise)),
            AgentBehavior::Concise
        );
        assert_eq!(
            AgentBehavior::Thorough.resolve_with(None),
            AgentBehavior::Thorough
        );
        let mut system = "base".to_string();
        ensure_harness_block_with_options(
            &mut system,
            "openai",
            "gpt-4o-mini",
            true,
            AgentBehavior::Concise,
        );
        assert!(system.contains("Comportamiento elegido por el usuario (Conciso)"));
        ensure_harness_block_with_options(
            &mut system,
            "openai",
            "gpt-4o-mini",
            true,
            AgentBehavior::Thorough,
        );
        assert_eq!(system.matches(HARNESS_START).count(), 1);
        assert!(system.contains("Comportamiento elegido por el usuario (Exhaustivo)"));
        assert!(!system.contains("(Conciso)"));
        // La línea de comportamiento va después del ajuste de familia.
        assert!(system.contains("Ajuste del modelo:"));
    }

    #[test]
    fn protocolo_omite_pod_cuando_esta_desactivado() {
        let normal = harness_prompt_with_pod("openai", "gpt-4o-mini", true);
        assert!(normal.contains("Ciclo POD"));
        assert!(normal.contains("`pod`"));
        let without = harness_prompt_with_pod("openai", "gpt-4o-mini", false);
        assert!(!without.contains("Ciclo POD"));
        assert!(!without.contains("`pod`"));
        assert!(without.contains("Contrato de evidencia"));
        let mut system = "base".to_string();
        ensure_harness_block(&mut system, "openai", "gpt-4o-mini");
        assert!(system.contains("Ciclo POD"));
        ensure_harness_block_with_pod(&mut system, "openai", "gpt-4o-mini", false);
        assert!(!system.contains("Ciclo POD"));
        assert_eq!(system.matches(HARNESS_START).count(), 1);
    }

    #[test]
    fn refresca_bloque_sin_duplicarlo() {
        let mut system = "base".to_string();
        ensure_harness_block(&mut system, "openai", "gpt-4o-mini");
        assert_eq!(system.matches(HARNESS_START).count(), 1);
        assert!(system.contains("OpenAI / GPT"));
        ensure_harness_block(&mut system, "anthropic", "claude-sonnet-4");
        assert_eq!(system.matches(HARNESS_START).count(), 1);
        assert!(!system.contains("OpenAI / GPT"));
        assert!(system.contains("Claude (Anthropic)"));
        assert!(system.starts_with("base"));
    }

    #[test]
    fn proveedor_nim_con_cualquier_modelo_es_nemotron() {
        assert_eq!(
            ModelFamily::detect("nim", "meta/llama-3.1-70b"),
            ModelFamily::Nemotron
        );
        assert_eq!(
            ModelFamily::detect("nvidia", "meta/llama-3.1-70b"),
            ModelFamily::Nemotron
        );
    }

    #[test]
    fn lista_compacta_cuenta_solo_elementos_validos() {
        let items = vec![
            "  ".to_string(),
            "a.rs".to_string(),
            String::new(),
            "b.rs".to_string(),
        ];
        assert_eq!(compact_list(&items, 2, 10), "a.rs, b.rs");
        let big = vec![
            "x".repeat(20),
            "y".to_string(),
            "z".to_string(),
            "w".to_string(),
        ];
        assert_eq!(compact_list(&big, 2, 5), "xxxxx…, y, +2 más");
    }

    #[test]
    fn refresca_bloque_con_marcadores_corruptos_o_duplicados() {
        let mut orphan = format!("base {HARNESS_END} cola");
        ensure_harness_block(&mut orphan, "openai", "gpt-4o-mini");
        assert_eq!(orphan.matches(HARNESS_START).count(), 1);
        assert_eq!(orphan.matches(HARNESS_END).count(), 1);

        let mut reversed = format!("base {HARNESS_END} {HARNESS_START} viejo");
        ensure_harness_block(&mut reversed, "openai", "gpt-4o-mini");
        assert_eq!(reversed.matches(HARNESS_START).count(), 1);
        assert_eq!(reversed.matches(HARNESS_END).count(), 1);
        assert!(reversed.starts_with("base"));

        let mut duplicated = harness_prompt("openai", "gpt-4o-mini");
        duplicated.push_str("\n\notro\n");
        duplicated.push_str(&harness_prompt("anthropic", "claude-sonnet-4"));
        ensure_harness_block(&mut duplicated, "openai", "gpt-4o-mini");
        assert_eq!(duplicated.matches(HARNESS_START).count(), 1);
        assert_eq!(duplicated.matches(HARNESS_END).count(), 1);
        assert!(!duplicated.contains("Claude (Anthropic)"));
    }

    #[test]
    fn recordatorio_de_sistema_compacto_y_omite_vacio() {
        assert_eq!(system_reminder(&LiveContext::default()), "");
        let reminder = system_reminder(&LiveContext {
            workspace: "C:/repo".into(),
            mode: "Plan".into(),
            active_model: "claude-sonnet-4".into(),
            open_files: vec!["src/main.rs".into(), "ui/app.slint".into()],
            skills: vec!["rust".into()],
            diagnostics: vec!["error[E0425]: no encontrado".into()],
            pod: "nivel 1 · checks: cargo check --workspace".into(),
        });
        assert!(reminder.starts_with("<system-reminder>"));
        assert!(reminder.ends_with("</system-reminder>"));
        assert!(reminder.contains("Modo activo: Plan"));
        assert!(reminder.contains("src/main.rs"));
        assert!(reminder.contains("Skills activas: rust"));
        assert!(reminder.contains("E0425"));
        assert!(reminder.contains("POD del turno: nivel 1"));
    }
}
