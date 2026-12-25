//! Filtro de seguridad y aprobación (estilo Claude Code).
//!
//! Precedencia estricta **Deny > Ask > Allow**. Las salvaguardas inmutables
//! (`.git`, `.kitsune`, configuración, `.env*` sensibles, `kitsune.db`) nunca
//! se permiten automáticamente: como mínimo exigen aprobación, incluso con
//! acceso completo.

use serde::{Deserialize, Serialize};

/// Decisión de permiso.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Allow,
    Ask,
    Deny,
}

/// Regla de permisos por herramienta y patrón de ruta (glob `*` y `?`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    /// Herramienta a la que aplica; `None` o `"*"` aplica a todas.
    pub tool: Option<String>,
    /// Patrón glob sobre la ruta normalizada con `/`.
    pub pattern: String,
    pub decision: Decision,
    pub reason: Option<String>,
}

impl Rule {
    pub fn new(pattern: impl Into<String>, decision: Decision) -> Self {
        Self {
            tool: None,
            pattern: pattern.into(),
            decision,
            reason: None,
        }
    }

    pub fn for_tool(mut self, tool: impl Into<String>) -> Self {
        self.tool = Some(tool.into());
        self
    }

    pub fn with_reason(mut self, reason: impl Into<String>) -> Self {
        self.reason = Some(reason.into());
        self
    }
}

/// Petición de permiso que hace una herramienta.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionRequest {
    pub tool: String,
    pub target: String,
}

impl PermissionRequest {
    pub fn new(tool: impl Into<String>, target: impl Into<String>) -> Self {
        Self {
            tool: tool.into(),
            target: target.into(),
        }
    }
}

/// Resultado de evaluar la política, con motivo y origen legibles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionDecision {
    pub decision: Decision,
    pub reason: String,
    pub origin: String,
}

/// Política de permisos del proyecto/sesión.
#[derive(Debug, Clone, Default)]
pub struct PermissionPolicy {
    pub rules: Vec<Rule>,
    pub full_access: bool,
}

impl PermissionPolicy {
    pub fn new(rules: Vec<Rule>, full_access: bool) -> Self {
        Self { rules, full_access }
    }

    /// Evalúa una petición aplicando Deny > Ask > Allow.
    pub fn decide(&self, request: &PermissionRequest) -> PermissionDecision {
        let target = normalize_target(&request.target);
        let matching: Vec<&Rule> = self
            .rules
            .iter()
            .filter(|rule| {
                let tool_matches = rule
                    .tool
                    .as_deref()
                    .map(|tool| tool == "*" || tool == request.tool)
                    .unwrap_or(true);
                tool_matches && wildcard_match(&rule.pattern, &target)
            })
            .collect();

        // 1. Deny gana siempre.
        if let Some(rule) = matching.iter().find(|rule| rule.decision == Decision::Deny) {
            return PermissionDecision {
                decision: Decision::Deny,
                reason: rule
                    .reason
                    .clone()
                    .unwrap_or_else(|| format!("denegado por la regla '{}'", rule.pattern)),
                origin: format!("regla:{}", rule.pattern),
            };
        }

        // 2. Salvaguardas inmutables: nunca Allow automático.
        let safeguard = safeguard_reason(&target);
        if let Some(reason) = safeguard {
            if let Some(rule) = matching.iter().find(|rule| rule.decision == Decision::Ask) {
                return PermissionDecision {
                    decision: Decision::Ask,
                    reason: rule
                        .reason
                        .clone()
                        .unwrap_or_else(|| format!("requiere aprobación ({reason})")),
                    origin: format!("regla:{}", rule.pattern),
                };
            }
            return PermissionDecision {
                decision: Decision::Ask,
                reason: format!("salvaguarda inmutable: {reason}"),
                origin: "salvaguarda".to_string(),
            };
        }

        // 3. Ask explícito.
        if let Some(rule) = matching.iter().find(|rule| rule.decision == Decision::Ask) {
            return PermissionDecision {
                decision: Decision::Ask,
                reason: rule
                    .reason
                    .clone()
                    .unwrap_or_else(|| format!("la regla '{}' pide aprobación", rule.pattern)),
                origin: format!("regla:{}", rule.pattern),
            };
        }

        // 4. Allow explícito.
        if let Some(rule) = matching
            .iter()
            .find(|rule| rule.decision == Decision::Allow)
        {
            return PermissionDecision {
                decision: Decision::Allow,
                reason: rule
                    .reason
                    .clone()
                    .unwrap_or_else(|| format!("permitido por la regla '{}'", rule.pattern)),
                origin: format!("regla:{}", rule.pattern),
            };
        }

        // 5. Sin reglas: acceso completo permite; por defecto se pregunta.
        if self.full_access {
            PermissionDecision {
                decision: Decision::Allow,
                reason: "acceso completo activado".to_string(),
                origin: "config".to_string(),
            }
        } else {
            PermissionDecision {
                decision: Decision::Ask,
                reason: "sin regla coincidente: se pide confirmación".to_string(),
                origin: "defecto".to_string(),
            }
        }
    }
}

/// Normaliza una ruta para compararla: separadores `/`, sin `./` inicial.
pub fn normalize_target(target: &str) -> String {
    let replaced = target.replace('\\', "/");
    let mut parts: Vec<&str> = Vec::new();
    for part in replaced.split('/') {
        match part {
            "" | "." => {}
            _ => parts.push(part),
        }
    }
    parts.join("/")
}

/// Devuelve el motivo si la ruta toca una salvaguarda inmutable.
pub fn safeguard_reason(target: &str) -> Option<&'static str> {
    let normalized = normalize_target(target);
    for component in normalized.split('/') {
        let lower = component.to_ascii_lowercase();
        if component == ".git" {
            return Some("componente .git protegido");
        }
        if component == ".kitsune" {
            return Some("directorio .kitsune protegido");
        }
        if lower == "kitsune.db" || lower == "kitsune.db-wal" || lower == "kitsune.db-shm" {
            return Some("base de datos interna de Kitsune");
        }
        if lower == "permissions-audit.jsonl" {
            return Some("registro de auditoría de permisos");
        }
        if lower == "kitsune.toml" || lower == "config.toml" {
            return Some("configuración de Kitsune");
        }
        if lower.starts_with(".env") {
            return Some("archivo .env sensible");
        }
    }
    None
}

/// Coincidencia glob simple: `*` cualquier secuencia, `?` un carácter.
pub fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let mut pi = 0usize;
    let mut ti = 0usize;
    let mut star: Option<usize> = None;
    let mut mark = 0usize;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            pi += 1;
            mark = ti;
        } else if let Some(star_pos) = star {
            pi = star_pos + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Regla persistida en `.kitsune/permissions.json` del proyecto.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StoredRule {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    pub pattern: String,
    pub decision: Decision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct StoredRulesFile {
    #[serde(default)]
    rules: Vec<StoredRule>,
}

/// Ruta del archivo de reglas del proyecto.
pub fn project_rules_path(root: &std::path::Path) -> std::path::PathBuf {
    root.join(".kitsune").join("permissions.json")
}

/// Carga las reglas persistentes del proyecto (vacío si no existe o es inválido).
pub fn load_project_rules(root: &std::path::Path) -> Vec<Rule> {
    let Ok(raw) = std::fs::read_to_string(project_rules_path(root)) else {
        return Vec::new();
    };
    let Ok(file) = serde_json::from_str::<StoredRulesFile>(&raw) else {
        return Vec::new();
    };
    file.rules
        .into_iter()
        .map(|stored| Rule {
            tool: stored.tool,
            pattern: stored.pattern,
            decision: stored.decision,
            reason: stored.reason,
        })
        .collect()
}

/// Guarda una regla Allow en `.kitsune/permissions.json` (idempotente).
pub fn save_project_rule(root: &std::path::Path, tool: &str, pattern: &str) -> Result<(), String> {
    let path = project_rules_path(root);
    let mut file = std::fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str::<StoredRulesFile>(&raw).ok())
        .unwrap_or_default();
    let exists = file.rules.iter().any(|rule| {
        rule.decision == Decision::Allow
            && rule.pattern == pattern
            && rule.tool.as_deref() == Some(tool)
    });
    if !exists {
        file.rules.push(StoredRule {
            tool: Some(tool.to_string()),
            pattern: pattern.to_string(),
            decision: Decision::Allow,
            reason: Some("permitido siempre en este proyecto".to_string()),
        });
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let body = serde_json::to_string_pretty(&file).map_err(|e| e.to_string())?;
    std::fs::write(&path, format!("{body}\n")).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(tool: &str, target: &str) -> PermissionRequest {
        PermissionRequest::new(tool, target)
    }

    #[test]
    fn reglas_de_proyecto_persisten_y_se_aplican() {
        let root = std::env::temp_dir().join(format!(
            "kitsune-v2-perms-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        assert!(load_project_rules(&root).is_empty());
        save_project_rule(&root, "write", "src/main.rs").unwrap();
        save_project_rule(&root, "write", "src/main.rs").unwrap();
        let rules = load_project_rules(&root);
        assert_eq!(rules.len(), 1);
        let policy = PermissionPolicy::new(rules, false);
        assert_eq!(
            policy.decide(&req("write", "src/main.rs")).decision,
            Decision::Allow
        );
        assert_eq!(
            policy.decide(&req("write", "src/otro.rs")).decision,
            Decision::Ask
        );
        // La salvaguarda sigue pidiendo confirmación pese a la regla Allow.
        save_project_rule(&root, "write", ".env").unwrap();
        let policy = PermissionPolicy::new(load_project_rules(&root), true);
        assert_eq!(policy.decide(&req("write", ".env")).decision, Decision::Ask);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn deny_gana_a_ask_y_allow() {
        let policy = PermissionPolicy::new(
            vec![
                Rule::new("src/**", Decision::Allow),
                Rule::new("src/secreto.rs", Decision::Ask),
                Rule::new("src/secreto.rs", Decision::Deny),
            ],
            true,
        );
        let decision = policy.decide(&req("read", "src/secreto.rs"));
        assert_eq!(decision.decision, Decision::Deny);
    }

    #[test]
    fn ask_gana_a_allow() {
        let policy = PermissionPolicy::new(
            vec![
                Rule::new("**", Decision::Allow),
                Rule::new("Cargo.toml", Decision::Ask),
            ],
            true,
        );
        let decision = policy.decide(&req("write", "Cargo.toml"));
        assert_eq!(decision.decision, Decision::Ask);
        assert!(decision.origin.starts_with("regla:"));
    }

    #[test]
    fn allow_explicito_se_respeta() {
        let policy = PermissionPolicy::new(vec![Rule::new("src/**", Decision::Allow)], false);
        assert_eq!(
            policy.decide(&req("read", "src/main.rs")).decision,
            Decision::Allow
        );
    }

    #[test]
    fn sin_reglas_pide_confirmacion_salvo_acceso_completo() {
        let normal = PermissionPolicy::default();
        assert_eq!(
            normal.decide(&req("read", "src/main.rs")).decision,
            Decision::Ask
        );
        let full = PermissionPolicy::new(vec![], true);
        assert_eq!(
            full.decide(&req("read", "src/main.rs")).decision,
            Decision::Allow
        );
    }

    #[test]
    fn salvaguardas_exigen_ask_aunque_haya_allow_y_acceso_completo() {
        let policy = PermissionPolicy::new(vec![Rule::new("**", Decision::Allow)], true);
        for target in [
            ".git/config",
            ".kitsune/MEMORY.md",
            ".env",
            ".env.local",
            "config/kitsune.toml",
            ".kitsune/kitsune.db",
            "logs/permissions-audit.jsonl",
        ] {
            let decision = policy.decide(&req("write", target));
            assert_eq!(
                decision.decision,
                Decision::Ask,
                "debería pedir confirmación para {target}"
            );
        }
    }

    #[test]
    fn deny_pesa_mas_que_la_salvaguarda() {
        let policy = PermissionPolicy::new(
            vec![Rule::new(".env*", Decision::Deny).for_tool("read")],
            true,
        );
        assert_eq!(policy.decide(&req("read", ".env")).decision, Decision::Deny);
        assert_eq!(policy.decide(&req("write", ".env")).decision, Decision::Ask);
    }

    #[test]
    fn reglas_filtran_por_herramienta() {
        let policy = PermissionPolicy::new(
            vec![Rule::new("**", Decision::Allow).for_tool("read")],
            false,
        );
        assert_eq!(
            policy.decide(&req("read", "a/b.txt")).decision,
            Decision::Allow
        );
        assert_eq!(
            policy.decide(&req("write", "a/b.txt")).decision,
            Decision::Ask
        );
    }

    #[test]
    fn comodines_y_normalizacion() {
        assert!(wildcard_match("src/**/*.rs", "src/a/b/main.rs"));
        assert!(wildcard_match("*.toml", "Cargo.toml"));
        assert!(!wildcard_match("src/*.rs", "tests/a.rs"));
        assert_eq!(normalize_target(".\\src\\main.rs"), "src/main.rs");
        assert_eq!(normalize_target("./a/./b"), "a/b");
    }
}
