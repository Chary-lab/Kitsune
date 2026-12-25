//! Roles y comportamiento del agente:
//! - `SubagentProfile`: perfil (Rápido / Equilibrado / Inteligente) con el que se
//!   elige automáticamente el modelo de `spawn_subagent` entre los modelos
//!   disponibles con credenciales.
//! - `AgentBehavior`: estilo de trabajo (Equilibrado / Directo / Exhaustivo /
//!   Proactivo) que se inyecta en el prompt de sistema.

use serde::{Deserialize, Serialize};

use crate::agent::models::ModelSpec;

/// Perfil del modelo usado por `spawn_subagent` cuando no hay modelo explícito.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentProfile {
    /// Prioriza latencia/coste: p. ej. Luna, Haiku, Flash, mini, lightning…
    #[default]
    Fast,
    /// Equilibra velocidad y calidad: p. ej. Sol, Sonnet, Gemini Pro, 4o-class…
    Balanced,
    /// Prioriza razonamiento/calidad: p. ej. Astra, Opus, R1, o-series, 120B…
    Smart,
}

impl SubagentProfile {
    pub const ALL: [SubagentProfile; 3] = [
        SubagentProfile::Fast,
        SubagentProfile::Balanced,
        SubagentProfile::Smart,
    ];

    pub fn label(self) -> &'static str {
        match self {
            SubagentProfile::Fast => "Rápido",
            SubagentProfile::Balanced => "Equilibrado",
            SubagentProfile::Smart => "Inteligente",
        }
    }

    pub fn hint(self) -> &'static str {
        match self {
            SubagentProfile::Fast => {
                "p. ej. Luna, Haiku, Flash, mini, lightning: rápidos y económicos para explorar."
            }
            SubagentProfile::Balanced => {
                "p. ej. Sol, Sonnet, Gemini Pro, 4o-class: equilibrio entre latencia y calidad."
            }
            SubagentProfile::Smart => {
                "p. ej. Astra, Opus, R1, o-series, 120B: potentes para razonamiento profundo."
            }
        }
    }
}

/// Comportamiento de trabajo del agente (Ajustes → Comportamiento).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentBehavior {
    #[default]
    Balanced,
    Direct,
    Thorough,
    Proactive,
}

impl AgentBehavior {
    pub const ALL: [AgentBehavior; 4] = [
        AgentBehavior::Balanced,
        AgentBehavior::Direct,
        AgentBehavior::Thorough,
        AgentBehavior::Proactive,
    ];

    pub fn label(self) -> &'static str {
        match self {
            AgentBehavior::Balanced => "Equilibrado",
            AgentBehavior::Direct => "Directo",
            AgentBehavior::Thorough => "Exhaustivo",
            AgentBehavior::Proactive => "Proactivo",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            AgentBehavior::Balanced => {
                "Directo y preciso: equilibra exploración, cambios y verificación. Recomendado."
            }
            AgentBehavior::Direct => {
                "Respuestas breves y mínimos pasos: ideal para dudas rápidas o modelos frugales."
            }
            AgentBehavior::Thorough => {
                "Planifica, explora a fondo y verifica con calma; ideal para refactors delicados."
            }
            AgentBehavior::Proactive => {
                "Toma iniciativa y encadena pasos sin pedir confirmaciones innecesarias; respeta permisos y salvaguardas."
            }
        }
    }

    /// Instrucción que se inyecta en el prompt de sistema del agente.
    pub fn guidance(self) -> &'static str {
        match self {
            AgentBehavior::Balanced => {
                "Equilibra exploración y acción: lee lo justo antes de editar, verifica con evidencia y responde con claridad y sin relleno."
            }
            AgentBehavior::Direct => {
                "Sé breve y frugal: respuestas cortas, mínimos pasos y lecturas acotadas; evita explicar lo obvio y no amplíes el alcance sin pedirlo."
            }
            AgentBehavior::Thorough => {
                "Sé minucioso: planifica antes de tocar código, revisa casos límite, lee el contexto suficiente, verifica con la escalera de checks y documenta riesgos o supuestos."
            }
            AgentBehavior::Proactive => {
                "Actúa con iniciativa: resuelve lo que puedas con herramientas sin pedir confirmaciones innecesarias, encadena pasos y cierra con evidencia; pregunta solo ante una decisión bloqueante o ambigua. Respeta siempre los permisos y salvaguardas."
            }
        }
    }
}

/// Rol de un sub-agente lanzado con `spawn_subagent`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentRole {
    /// Tareas completas: explorar, editar y ejecutar.
    General,
    /// Solo lectura (mapa/grep/find/json/read_file).
    #[default]
    Explorer,
    /// Escribe/ejecuta tests y verificaciones y reporta evidencia.
    Tester,
}

/// Herramientas de solo lectura permitidas a Explorador (y en modo PLAN).
const SUBAGENT_READ_TOOLS: [&str; 9] = [
    "blood_map",
    "blood_grep",
    "blood_find",
    "blood_json",
    "read_file",
    "skill",
    "web_search",
    "web_fetch",
    "process_list",
];
/// Herramientas de escritura/ejecución/verificación.
const SUBAGENT_WRITE_TOOLS: [&str; 7] = [
    "edit_file",
    "write_file",
    "create_project",
    "exec_shell",
    "blood_verify",
    "blood_run",
    "process_kill",
];

impl SubagentRole {
    pub const ALL: [SubagentRole; 3] = [
        SubagentRole::General,
        SubagentRole::Explorer,
        SubagentRole::Tester,
    ];

    /// Identificador estable (minúsculas) para prompts/telemetría.
    #[cfg(test)]
    pub fn id(self) -> &'static str {
        match self {
            SubagentRole::General => "general",
            SubagentRole::Explorer => "explorer",
            SubagentRole::Tester => "tester",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            SubagentRole::General => "General",
            SubagentRole::Explorer => "Explorador",
            SubagentRole::Tester => "Tester",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            SubagentRole::General => {
                "Tareas completas: explora, edita archivos y ejecuta comandos o verificaciones."
            }
            SubagentRole::Explorer => {
                "Solo lectura: investiga con blood_map, blood_grep, blood_find, blood_json, read_file y acceso a internet (web_search/web_fetch)."
            }
            SubagentRole::Tester => {
                "Escribe y ejecuta tests y verificaciones, y reporta la evidencia obtenida."
            }
        }
    }

    /// Parsea un rol escrito por el usuario/modelo (acepta alias en español).
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "general" | "generalista" => Some(SubagentRole::General),
            "explorer" | "explorador" | "explore" | "exploracion" | "exploración" => {
                Some(SubagentRole::Explorer)
            }
            "tester" | "test" | "tests" | "testing" | "verificador" => Some(SubagentRole::Tester),
            _ => None,
        }
    }

    /// ¿El rol puede modificar archivos/ejecutar acciones?
    pub fn can_edit(self) -> bool {
        matches!(self, SubagentRole::General | SubagentRole::Tester)
    }

    /// Límite de pasos recomendado para el sub-agente.
    pub fn max_steps(self) -> u32 {
        match self {
            // Explorador investiga en repo + internet (búsqueda, lecturas y resumen).
            SubagentRole::Explorer => 6,
            // General/Tester encadenan exploración, edición/verificación y cierre.
            SubagentRole::General | SubagentRole::Tester => 8,
        }
    }

    /// ¿El rol puede invocar `tool`? `spawn_subagent` nunca; Explorer o modo
    /// PLAN solo herramientas de lectura; General/Tester las de escritura y
    /// verificación del catálogo.
    pub fn tool_allowed(self, tool: &str, plan_mode: bool) -> bool {
        // Ni sub-agentes anidados, ni preguntas al usuario, ni memoria/propuestas
        // desde sub-agentes (la memoria y las propuestas son del agente principal).
        if matches!(
            tool,
            "spawn_subagent" | "question" | "memory" | "propose_learning"
        ) {
            return false;
        }
        if plan_mode || self == SubagentRole::Explorer {
            return SUBAGENT_READ_TOOLS.contains(&tool);
        }
        SUBAGENT_READ_TOOLS.contains(&tool) || SUBAGENT_WRITE_TOOLS.contains(&tool)
    }

    /// Prompt de sistema específico del rol.
    pub fn system_prompt(self) -> &'static str {
        match self {
            SubagentRole::Explorer => {
                "Eres un sub-agente Explorador de Kitsune en modo SOLO LECTURA. Investiga en el workspace con blood_map, blood_grep, blood_find, blood_json, read_file y skill, y en internet con web_search (busca) y web_fetch (lee la página más relevante). Tienes acceso a internet: úsalo para documentación, APIs, errores o cualquier dato externo al workspace, cita las URLs que uses y no inventes datos que no hayas consultado. Nunca edites archivos ni ejecutes shell ni llames a spawn_subagent. Responde en el idioma del objetivo con un resumen conciso (máx. 220 palabras): hallazgos clave, rutas, símbolos y URLs relevantes."
            }
            SubagentRole::General => {
                "Eres un sub-agente General de Kitsune. Puedes explorar el repositorio, editar archivos (edit_file/write_file), crear carpetas de proyecto (create_project), ejecutar comandos o verificaciones (exec_shell/blood_verify/blood_run) y consultar skills con skill. También tienes acceso a internet: usa web_search y web_fetch si el objetivo requiere documentación, APIs o cualquier dato externo, y cita las URLs que uses. Trabaja con pasos acotados, no invoques spawn_subagent y cierra con un resumen conciso en el idioma del objetivo: qué hiciste, archivos tocados, comandos, resultado/evidencia y URLs consultadas."
            }
            SubagentRole::Tester => {
                "Eres un sub-agente Tester de Kitsune. Tu especialidad es diseñar/ejecutar pruebas y verificaciones: usa blood_verify, blood_run y exec_shell, y crea o ajusta archivos de test con write_file/edit_file cuando haga falta. Si necesitas documentación externa (APIs, errores, versiones), puedes investigar en internet con web_search y web_fetch y citar las URLs. Evita cambiar código de producción salvo que sea imprescindible; no invoques spawn_subagent. Cierra con un resumen conciso en el idioma del objetivo: pruebas/comandos ejecutados, resultado (pass/fail), salida relevante y siguientes pasos."
            }
        }
    }
}

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| haystack.contains(n))
}

/// Puntuación de "rapidez" (mayor = más rápido/ligero).
pub fn fast_score(id: &str) -> i32 {
    let id = id.to_ascii_lowercase();
    let mut score = 0;
    for (key, weight) in [
        ("nano", 6),
        ("mini", 5),
        ("flash", 6),
        ("lightning", 6),
        ("haiku", 5),
        ("instant", 5),
        ("small", 4),
        ("fast", 5),
        ("lite", 5),
        ("turbo", 3),
        ("scout", 4),
        ("grok-code", 4),
        ("coder", 2),
        ("1b", 4),
        ("3b", 4),
        ("4b", 3),
        ("7b", 3),
        ("8b", 3),
        ("9b", 2),
    ] {
        if id.contains(key) {
            score += weight;
        }
    }
    let penalties: [(&str, i32); 11] = [
        ("opus", -6),
        ("405b", -6),
        ("large", -3),
        ("pro", -2),
        ("max", -3),
        ("r1", -4),
        ("reasoner", -5),
        ("thinking", -4),
        ("super", -3),
        ("120b", -5),
        ("70b", -3),
    ];
    for (key, penalty) in penalties {
        if id.contains(key) {
            score += penalty;
        }
    }
    score
}

/// Puntuación de "inteligencia" (mayor = más capaz para razonamiento).
pub fn smart_score(id: &str) -> i32 {
    let id = id.to_ascii_lowercase();
    let mut score = 0;
    for (key, weight) in [
        ("opus", 9),
        ("sonnet", 6),
        ("gpt-5", 7),
        ("gpt-4o", 4),
        ("o3", 6),
        ("o4", 6),
        ("pro", 5),
        ("max", 4),
        ("ultra", 7),
        ("reasoner", 7),
        ("thinking", 5),
        ("deepseek-r1", 8),
        ("r1", 5),
        ("405b", 8),
        ("120b", 6),
        ("70b", 5),
        ("72b", 5),
        ("32b", 4),
        ("30b", 3),
        ("35b", 3),
        ("large", 4),
        ("super", 4),
        ("claude", 2),
        ("gpt-4", 2),
        ("gemini", 2),
        ("qwen", 2),
    ] {
        if id.contains(key) {
            score += weight;
        }
    }
    let penalties: [(&str, i32); 14] = [
        ("mini", -4),
        ("flash", -5),
        ("nano", -6),
        ("lightning", -5),
        ("haiku", -4),
        ("small", -4),
        ("lite", -5),
        ("instant", -4),
        ("1b", -4),
        ("3b", -4),
        ("4b", -3),
        ("7b", -4),
        ("8b", -3),
        ("9b", -3),
    ];
    for (key, penalty) in penalties {
        if id.contains(key) {
            score += penalty;
        }
    }
    score
}

/// Puntuación de equilibrio: buena calidad sin pagar los modelos extremos.
pub fn balanced_score(id: &str) -> i32 {
    let id_lower = id.to_ascii_lowercase();
    let mut score = fast_score(id) + smart_score(id);
    for (key, bonus) in [
        ("sonnet", 4),
        ("coder", 4),
        ("chat", 3),
        ("medium", 4),
        ("v3", 3),
        ("mixtral", 2),
        ("gpt-4o", 2),
        ("grok-code", 3),
    ] {
        if id_lower.contains(key) {
            score += bonus;
        }
    }
    if contains_any(
        &id_lower,
        &["mini", "flash", "nano", "haiku", "instant", "lite"],
    ) {
        score -= 2;
    }
    score
}

/// Elige el modelo para `spawn_subagent`:
/// 1. Si hay un modelo explícito de un proveedor activo, se usa.
/// 2. Si no, se puntúan los modelos de proveedores con API activa según el
///    perfil y se elige el mejor (desempate: mismo proveedor que el modelo
///    activo, luego orden).
/// 3. Devuelve `None` si no hay ningún modelo de proveedor con API activa.
pub fn pick_subagent_model<F>(
    models: &[ModelSpec],
    has_credentials: F,
    explicit: Option<&str>,
    profile: SubagentProfile,
    current_id: &str,
) -> Option<ModelSpec>
where
    F: Fn(&ModelSpec) -> bool,
{
    if let Some(id) = explicit
        && let Some(spec) = models.iter().find(|m| m.id == id)
        && has_credentials(spec)
    {
        return Some(spec.clone());
    }
    let current = models.iter().find(|m| m.id == current_id);
    let current_provider = current.map(|m| m.provider_label.as_str());
    let mut best: Option<(&ModelSpec, i32, bool)> = None;
    for spec in models {
        if !has_credentials(spec) {
            continue;
        }
        let score = match profile {
            SubagentProfile::Fast => fast_score(&spec.id),
            SubagentProfile::Balanced => balanced_score(&spec.id),
            SubagentProfile::Smart => smart_score(&spec.id),
        };
        let same_provider = current_provider == Some(spec.provider_label.as_str());
        let better = match best {
            None => true,
            Some((best_spec, best_score, best_same)) => {
                score > best_score
                    || (score == best_score && !spec.is_local() && best_spec.is_local())
                    || (score == best_score
                        && spec.is_local() == best_spec.is_local()
                        && same_provider
                        && !best_same)
            }
        };
        if better {
            best = Some((spec, score, same_provider));
        }
    }
    best.map(|(spec, _, _)| spec.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::models::build_catalog;

    fn catalog_with_extra() -> Vec<ModelSpec> {
        let mut models = build_catalog();
        let template = models[0].clone();
        let extra = |id: &str| {
            let mut m = template.clone();
            m.id = id.to_string();
            m.display = id.to_string();
            m.provider_label = "OpenCode Zen".to_string();
            m.kind = crate::agent::models::ProviderKind::OpenAiCompatible;
            m.key_env = "OPENCODE_API_KEY";
            m.base_url_env = "OPENCODE_BASE_URL";
            m.default_base_url = "https://opencode.ai/zen/v1".to_string();
            m
        };
        // Insertar clones de specs reales con ids de ejemplo de OpenCode Zen.
        models.push(extra("grok-code"));
        models.push(extra("qwen3-coder"));
        models.push(extra("claude-opus-4-1"));
        models
    }

    #[test]
    fn perfil_rapido_elige_modelo_ligero() {
        let models = catalog_with_extra();
        let picked = pick_subagent_model(
            &models,
            |m| !m.is_mock(),
            None,
            SubagentProfile::Fast,
            "gpt-4o",
        )
        .expect("modelo");
        let id = picked.id.to_ascii_lowercase();
        assert!(
            ["mini", "haiku", "lightning", "flash", "grok-code"]
                .iter()
                .any(|k| id.contains(k)),
            "esperaba modelo ligero, salió {id}"
        );
    }

    #[test]
    fn perfil_inteligente_elige_modelo_potente() {
        let models = catalog_with_extra();
        let picked = pick_subagent_model(
            &models,
            |m| !m.is_mock(),
            None,
            SubagentProfile::Smart,
            "gpt-4o",
        )
        .expect("modelo");
        let id = picked.id.to_ascii_lowercase();
        assert!(
            ["opus", "120b", "sonnet", "gpt-4o"]
                .iter()
                .any(|k| id.contains(k)),
            "esperaba modelo potente, salió {id}"
        );
        assert!(!id.contains("mini") && !id.contains("haiku") && !id.contains("lightning"));
    }

    #[test]
    fn perfil_equilibrado_y_respeto_de_credenciales_y_explicito() {
        let models = catalog_with_extra();
        let picked = pick_subagent_model(
            &models,
            |m| !m.is_mock(),
            None,
            SubagentProfile::Balanced,
            "gpt-4o",
        )
        .expect("modelo");
        let id = picked.id.to_ascii_lowercase();
        assert!(
            ["sonnet", "gpt-4o", "qwen3-coder", "grok-code"]
                .iter()
                .any(|k| id.contains(k)),
            "esperaba modelo equilibrado, salió {id}"
        );

        // Solo hay credencial para OpenCode Zen: debe elegir de ese proveedor.
        let picked = pick_subagent_model(
            &models,
            |m| m.provider_label == "OpenCode Zen",
            None,
            SubagentProfile::Fast,
            "gpt-4o",
        )
        .expect("modelo");
        assert_eq!(picked.provider_label, "OpenCode Zen");
        assert_eq!(picked.id, "grok-code");

        // Explícito válido manda.
        let picked = pick_subagent_model(
            &models,
            |m| !m.is_mock(),
            Some("gpt-4o-mini"),
            SubagentProfile::Smart,
            "gpt-4o",
        )
        .expect("modelo");
        assert_eq!(picked.id, "gpt-4o-mini");

        // Explícito sin credenciales se ignora y cae al perfil.
        let picked = pick_subagent_model(
            &models,
            |m| m.provider_label == "OpenCode Zen",
            Some("gpt-4o-mini"),
            SubagentProfile::Smart,
            "gpt-4o",
        )
        .expect("modelo");
        assert_eq!(picked.id, "claude-opus-4-1");

        // Sin credenciales para nada → None.
        assert!(pick_subagent_model(&models, |_| false, None, SubagentProfile::Fast, "").is_none());
    }

    #[test]
    fn auto_solo_elige_proveedores_activos() {
        let models = catalog_with_extra();
        for profile in SubagentProfile::ALL {
            let picked = pick_subagent_model(
                &models,
                |m| m.provider_label == "NVIDIA NIM",
                None,
                profile,
                "gpt-4o",
            )
            .expect("modelo de NVIDIA NIM");
            assert_eq!(
                picked.provider_label, "NVIDIA NIM",
                "perfil {:?} no debe elegir modelos de proveedores inactivos",
                profile
            );
            assert!(!picked.is_mock());
        }
        // Un explícito de otro proveedor tampoco entra si no está activo.
        assert!(
            pick_subagent_model(
                &models,
                |m| m.provider_label == "NVIDIA NIM",
                Some("gpt-4o-mini"),
                SubagentProfile::Fast,
                "gpt-4o",
            )
            .is_some_and(|m| m.provider_label == "NVIDIA NIM")
        );
        // Sin proveedores activos → None.
        assert!(
            pick_subagent_model(&models, |_| false, None, SubagentProfile::Smart, "gpt-4o")
                .is_none()
        );
    }

    #[test]
    fn perfiles_auto_muestran_ejemplos_ilustrativos() {
        for profile in SubagentProfile::ALL {
            let hint = profile.hint();
            assert!(hint.starts_with("p. ej."), "{profile:?}: {hint}");
            assert!(!hint.contains("Ahora:"), "{profile:?}: {hint}");
            assert!(
                hint.chars().count() <= 110,
                "{profile:?} demasiado largo: {hint}"
            );
        }
        assert!(SubagentProfile::Fast.hint().contains("Luna"));
        assert!(SubagentProfile::Balanced.hint().contains("Sol"));
        assert!(SubagentProfile::Smart.hint().contains("Astra"));
        assert!(!SubagentProfile::Smart.hint().contains("flash"));
    }

    #[test]
    fn comportamiento_expone_etiquetas_y_guias() {
        for behavior in AgentBehavior::ALL {
            assert!(!behavior.label().is_empty());
            assert!(!behavior.description().is_empty());
            assert!(!behavior.guidance().is_empty());
        }
        assert_eq!(AgentBehavior::default(), AgentBehavior::Balanced);
        assert_eq!(SubagentProfile::default(), SubagentProfile::Fast);
    }

    #[test]
    fn roles_subagente_ids_labels_parse_y_prompts() {
        assert_eq!(SubagentRole::default(), SubagentRole::Explorer);
        assert_eq!(SubagentRole::ALL.len(), 3);
        for role in SubagentRole::ALL {
            assert!(!role.id().is_empty());
            assert!(!role.label().is_empty());
            assert!(!role.description().is_empty());
            assert!(!role.system_prompt().is_empty());
            assert_eq!(SubagentRole::parse(role.id()), Some(role));
        }
        assert_eq!(
            SubagentRole::parse("  GENERAL "),
            Some(SubagentRole::General)
        );
        assert_eq!(
            SubagentRole::parse("generalista"),
            Some(SubagentRole::General)
        );
        assert_eq!(
            SubagentRole::parse("explorador"),
            Some(SubagentRole::Explorer)
        );
        assert_eq!(
            SubagentRole::parse("exploración"),
            Some(SubagentRole::Explorer)
        );
        assert_eq!(SubagentRole::parse("explore"), Some(SubagentRole::Explorer));
        assert_eq!(SubagentRole::parse("Tests"), Some(SubagentRole::Tester));
        assert_eq!(SubagentRole::parse("testing"), Some(SubagentRole::Tester));
        assert_eq!(
            SubagentRole::parse("verificador"),
            Some(SubagentRole::Tester)
        );
        assert_eq!(SubagentRole::parse("otro"), None);
        assert_eq!(SubagentRole::General.id(), "general");
        assert_eq!(SubagentRole::Explorer.label(), "Explorador");
        assert_eq!(SubagentRole::Tester.label(), "Tester");
    }

    #[test]
    fn roles_subagente_permisos_pasos_y_edicion() {
        assert!(!SubagentRole::Explorer.can_edit());
        assert!(SubagentRole::General.can_edit());
        assert!(SubagentRole::Tester.can_edit());
        assert_eq!(SubagentRole::Explorer.max_steps(), 6);
        assert_eq!(SubagentRole::General.max_steps(), 8);
        assert_eq!(SubagentRole::Tester.max_steps(), 8);

        // Nadie puede lanzar sub-agentes, preguntar al usuario, ni tocar memoria
        // o propuestas de aprendizaje.
        for role in SubagentRole::ALL {
            assert!(!role.tool_allowed("spawn_subagent", false));
            assert!(!role.tool_allowed("spawn_subagent", true));
            assert!(
                !role.tool_allowed("question", false),
                "{role:?} no puede usar question"
            );
            assert!(
                !role.tool_allowed("question", true),
                "{role:?} no puede usar question en PLAN"
            );
            for blocked in ["memory", "propose_learning"] {
                assert!(
                    !role.tool_allowed(blocked, false),
                    "{role:?} no puede usar {blocked}"
                );
                assert!(
                    !role.tool_allowed(blocked, true),
                    "{role:?} no puede usar {blocked} en PLAN"
                );
            }
        }
        // Explorer: solo lectura (incluye skills y acceso a internet).
        for tool in [
            "blood_map",
            "blood_grep",
            "blood_find",
            "blood_json",
            "read_file",
            "skill",
            "web_search",
            "web_fetch",
            "process_list",
        ] {
            assert!(
                SubagentRole::Explorer.tool_allowed(tool, false),
                "explorer {tool}"
            );
            assert!(
                SubagentRole::Explorer.tool_allowed(tool, true),
                "explorer PLAN {tool}"
            );
        }
        for tool in [
            "edit_file",
            "write_file",
            "create_project",
            "exec_shell",
            "blood_verify",
            "blood_run",
            "process_kill",
            "x",
        ] {
            assert!(!SubagentRole::Explorer.tool_allowed(tool, false));
        }
        // General: catálogo completo salvo spawn_subagent/memoria/propuestas; en PLAN solo lectura.
        for tool in [
            "blood_map",
            "blood_grep",
            "blood_find",
            "blood_json",
            "read_file",
            "skill",
            "process_list",
            "process_kill",
            "edit_file",
            "write_file",
            "create_project",
            "exec_shell",
            "blood_verify",
            "blood_run",
        ] {
            assert!(
                SubagentRole::General.tool_allowed(tool, false),
                "general {tool}"
            );
            assert!(
                SubagentRole::Tester.tool_allowed(tool, false),
                "tester {tool}"
            );
        }
        assert!(!SubagentRole::General.tool_allowed("desconocida", false));
        assert!(!SubagentRole::General.tool_allowed("edit_file", true));
        assert!(!SubagentRole::General.tool_allowed("create_project", true));
        assert!(SubagentRole::General.tool_allowed("read_file", true));
        assert!(SubagentRole::General.tool_allowed("skill", true));
        assert!(SubagentRole::Tester.tool_allowed("skill", true));
        assert!(!SubagentRole::Tester.tool_allowed("exec_shell", true));
        assert!(!SubagentRole::Tester.tool_allowed("blood_verify", true));
        assert!(!SubagentRole::Tester.tool_allowed("create_project", true));
        assert!(SubagentRole::Tester.tool_allowed("blood_grep", true));
    }
}
