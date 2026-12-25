//! POD (Organic Driven Development + TDD): contrato por turno con objetivo,
//! definición de terminado (DoD) y escalera de checks por stack. El agente lo
//! declara antes de editar (`pod` acción `plan`) y lo cierra ejecutando los
//! checks (`pod` acción `check`), que cuentan como evidencia verificable.

use std::path::Path;

use serde::{Deserialize, Serialize};

/// Número máximo de checks explícitos aceptados en una ejecución POD.
pub const MAX_POD_CHECKS: usize = 8;

/// Interpreta el valor de `KITSUNE_POD`: `0/false/no/off` apaga y
/// `1/true/yes/on` enciende; cualquier otro valor equivale a «sin override».
pub fn parse_env_flag(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "0" | "false" | "no" | "off" => Some(false),
        "1" | "true" | "yes" | "on" => Some(true),
        _ => None,
    }
}

/// Override explícito por entorno (`KITSUNE_POD`), si existe.
pub fn env_override() -> Option<bool> {
    std::env::var("KITSUNE_POD")
        .ok()
        .and_then(|raw| parse_env_flag(&raw))
}

/// Resuelve si el ciclo POD está activo combinando el ajuste persistido
/// (`providers.json`) con el override de entorno. El entorno tiene prioridad.
pub fn resolve_enabled_with(setting: bool, override_flag: Option<bool>) -> bool {
    override_flag.unwrap_or(setting)
}

/// Como `resolve_enabled_with`, leyendo `KITSUNE_POD`.
pub fn resolve_enabled(setting: bool) -> bool {
    resolve_enabled_with(setting, env_override())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PodContract {
    pub objective: String,
    pub definition_of_done: Vec<String>,
    pub checks: Vec<String>,
    pub level: u8,
}

/// Detecta el stack del workspace y propone checks ejecutables.
pub fn detect_checks(root: &Path) -> Vec<String> {
    let mut checks = Vec::new();
    if root.join("Cargo.toml").exists() {
        checks.push("cargo check --workspace".to_string());
        checks.push("cargo test --workspace".to_string());
    }
    if root.join("package.json").exists() {
        checks.push("npm test".to_string());
    }
    if root.join("pyproject.toml").exists() || root.join("requirements.txt").exists() {
        checks.push("pytest -q".to_string());
    }
    if checks.is_empty() {
        checks.push("revisar cambios manualmente".to_string());
    }
    checks
}

/// Nivel estimado: 0 charla, 1 cambio pequeño, 2 toca 3+ archivos o rutas
/// sensibles, planes o checks.
pub fn estimate_level(objective: &str, touched_files: usize, sensitive: bool) -> u8 {
    let lower = objective.to_lowercase();
    if touched_files >= 3 || sensitive || lower.contains("plan") || lower.contains("refactor") {
        2
    } else if lower.contains("arregla")
        || lower.contains("cambia")
        || touched_files > 0
        || lower.contains("implementa")
    {
        1
    } else {
        0
    }
}

/// Construye el contrato POD de un turno.
pub fn build_contract(
    root: &Path,
    objective: &str,
    touched_files: usize,
    sensitive: bool,
) -> PodContract {
    let checks = detect_checks(root);
    let level = estimate_level(objective, touched_files, sensitive);
    let mut definition_of_done = vec![
        "El cambio resuelve el objetivo indicado.".to_string(),
        "Los checks propuestos pasan o se explica por qué no aplican.".to_string(),
    ];
    if level >= 1 {
        definition_of_done.push(
            "El resultado queda verificado con evidencia (salida de checks/diff).".to_string(),
        );
    }
    if level >= 2 {
        definition_of_done.push("Existe un plan aprobado antes de editar (pod_plan).".to_string());
    }
    PodContract {
        objective: objective.to_string(),
        definition_of_done,
        checks,
        level,
    }
}

/// Plan POD construido a partir del contrato, con pasos según el nivel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PodPlan {
    pub objective: String,
    pub level: u8,
    pub steps: Vec<String>,
    pub checks: Vec<String>,
    pub definition_of_done: Vec<String>,
}

/// Construye el plan accionable de un turno POD (nivel 0/1/2).
pub fn build_plan(contract: &PodContract) -> PodPlan {
    let steps: Vec<String> = match contract.level {
        0 => vec!["Responder sin modificar el repositorio.".to_string()],
        1 => vec![
            "Inspeccionar el contexto mínimo necesario (grep/glob/read).".to_string(),
            "Aplicar el cambio más pequeño que resuelva el objetivo.".to_string(),
            "Ejecutar los checks propuestos y mostrar evidencia.".to_string(),
        ],
        _ => vec![
            "Investigar el repositorio y localizar los puntos de cambio.".to_string(),
            "Presentar el plan y obtener aprobación antes de editar.".to_string(),
            "Implementar por pasos atómicos verificables.".to_string(),
            "Ejecutar los checks en escalera y revisar el diff final.".to_string(),
        ],
    };
    PodPlan {
        objective: contract.objective.clone(),
        level: contract.level,
        steps,
        checks: contract.checks.clone(),
        definition_of_done: contract.definition_of_done.clone(),
    }
}

/// Texto compacto del contrato y su plan, listo para el agente o la CLI.
pub fn describe_plan(contract: &PodContract, plan: &PodPlan) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "POD · nivel {} · objetivo: {}\n",
        contract.level, contract.objective
    ));
    out.push_str("Plan:\n");
    for (index, step) in plan.steps.iter().enumerate() {
        out.push_str(&format!("  {}. {step}\n", index + 1));
    }
    out.push_str("Definición de terminado (DoD):\n");
    for item in &contract.definition_of_done {
        out.push_str(&format!("  - {item}\n"));
    }
    out.push_str("Checks:");
    for check in &contract.checks {
        out.push_str(&format!("\n  - {check}"));
    }
    out
}

/// Línea de apoyo para el contrato de evidencia: sugiere los checks POD del
/// stack detectado y recuerda que `pod` (acción `check`) cuenta como verificación.
pub fn checks_hint(root: &Path) -> String {
    let checks = detect_checks(root);
    format!(
        "\nChecks POD sugeridos para este workspace: {}. Ejecútalos con `shell` o directamente con `pod` (acción check); un `pod check` en verde cuenta como evidencia verificable.",
        checks.join(", ")
    )
}

/// Resumen legible de la escalera de checks ejecutada.
pub fn describe_result(result: &PodRunResult) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "POD · nivel {} · objetivo: {}\nResultados de checks:\n",
        result.level, result.objective
    ));
    for check in &result.results {
        let mark = if check.passed { "OK" } else { "FALLO" };
        out.push_str(&format!(
            "  [{mark}] {}\n    {}\n",
            check.check, check.summary
        ));
    }
    if result.passed {
        out.push_str("POD OK: todos los checks pasaron.");
    } else {
        let failed: Vec<&str> = result
            .results
            .iter()
            .filter(|item| !item.passed)
            .map(|item| item.check.as_str())
            .collect();
        out.push_str(&format!(
            "POD CON FALLOS: corrige antes de cerrar ({}).",
            if failed.is_empty() {
                "sin checks ejecutados".to_string()
            } else {
                failed.join(", ")
            }
        ));
    }
    out
}

/// Resultado de ejecutar un check del plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckResult {
    pub check: String,
    pub passed: bool,
    pub summary: String,
}

/// Resultado completo de una ejecución POD (escalera de checks).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PodRunResult {
    pub objective: String,
    pub level: u8,
    pub results: Vec<CheckResult>,
    pub passed: bool,
}

/// Ejecuta cada check con la herramienta `shell` del runtime (shims Blood).
pub fn run_checks(
    runtime: &crate::tools::ToolRuntime,
    objective: &str,
    level: u8,
    checks: &[String],
) -> PodRunResult {
    let mut results = Vec::new();
    for check in checks {
        let args = serde_json::json!({"command": check, "timeout_ms": 300_000});
        let (passed, summary) = match runtime.execute("shell", &args) {
            Ok(output) => {
                let text = output.plain_text();
                let summary: String = text
                    .lines()
                    .rev()
                    .take(6)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect::<Vec<_>>()
                    .join("\n");
                let summary = summary.chars().take(400).collect::<String>();
                (
                    !output.is_error,
                    if summary.is_empty() {
                        "(sin salida)".to_string()
                    } else {
                        summary
                    },
                )
            }
            Err(error) => (false, format!("ERROR {:?}: {}", error.code, error.message)),
        };
        results.push(CheckResult {
            check: check.clone(),
            passed,
            summary,
        });
    }
    let passed = results.iter().all(|result| result.passed);
    PodRunResult {
        objective: objective.to_string(),
        level,
        results,
        passed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detecta_cargo_y_niveles() {
        let root = std::env::temp_dir().join(format!("kitsune-v2-pod-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("Cargo.toml"), "[workspace]").unwrap();
        assert_eq!(detect_checks(&root)[0], "cargo check --workspace");
        assert_eq!(estimate_level("hola", 0, false), 0);
        assert_eq!(estimate_level("implementa el login", 1, false), 1);
        assert_eq!(estimate_level("cambia algo", 3, false), 2);
        assert_eq!(estimate_level("cambia algo", 0, true), 2);
        let contract = build_contract(&root, "implementa el login", 3, false);
        assert_eq!(contract.level, 2);
        assert!(contract
            .definition_of_done
            .iter()
            .any(|d| d.contains("pod_plan")));
        assert!(contract
            .checks
            .contains(&"cargo test --workspace".to_string()));
        let plan = build_plan(&contract);
        assert_eq!(plan.level, 2);
        assert!(plan.steps.iter().any(|step| step.contains("aprobación")));
        assert_eq!(
            build_plan(&build_contract(&root, "hola", 0, false))
                .steps
                .len(),
            1
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ejecuta_checks_y_detecta_fallos() {
        let root = std::env::temp_dir().join(format!("kitsune-v2-pod-run-{}", std::process::id()));
        let shims = root.join("shims");
        std::fs::create_dir_all(&root).unwrap();
        let runtime = crate::tools::ToolRuntime::new(&root).with_shims_dir(&shims);
        let result = run_checks(
            &runtime,
            "prueba",
            1,
            &["echo hola-pod".to_string(), "exit 7".to_string()],
        );
        assert_eq!(result.results.len(), 2);
        assert!(result.results[0].passed);
        assert!(result.results[0].summary.contains("hola-pod"));
        assert!(!result.results[1].passed);
        assert!(!result.passed);
        let text = describe_result(&result);
        assert!(text.contains("[OK] echo hola-pod"));
        assert!(text.contains("[FALLO] exit 7"));
        assert!(text.contains("POD CON FALLOS"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn interruptor_pod_combina_ajuste_y_entorno() {
        assert_eq!(parse_env_flag("0"), Some(false));
        assert_eq!(parse_env_flag(" false "), Some(false));
        assert_eq!(parse_env_flag("OFF"), Some(false));
        assert_eq!(parse_env_flag("1"), Some(true));
        assert_eq!(parse_env_flag("true"), Some(true));
        assert_eq!(parse_env_flag("on"), Some(true));
        assert_eq!(parse_env_flag("quizá"), None);
        assert!(resolve_enabled_with(true, None));
        assert!(!resolve_enabled_with(false, None));
        // El entorno pisa al ajuste persistido en ambos sentidos.
        assert!(!resolve_enabled_with(true, Some(false)));
        assert!(resolve_enabled_with(false, Some(true)));
    }

    #[test]
    fn describe_plan_incluye_nivel_pasos_dod_y_checks() {
        let root = std::env::temp_dir().join(format!("kitsune-v2-pod-desc-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("Cargo.toml"), "[workspace]").unwrap();
        let contract = build_contract(&root, "refactor del motor", 0, false);
        let plan = build_plan(&contract);
        let text = describe_plan(&contract, &plan);
        assert!(text.contains("POD · nivel 2"));
        assert!(text.contains("refactor del motor"));
        assert!(text.contains("Definición de terminado"));
        assert!(text.contains("cargo check --workspace"));
        assert!(text.contains("cargo test --workspace"));
        assert!(text.contains("1. "));
        let _ = std::fs::remove_dir_all(&root);
    }
}
