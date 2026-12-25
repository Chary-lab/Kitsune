//! Sello de evidencia del harness (inspirado en ODD/RDD de Gentle-AI y en el
//! «tener una comprobación antes de terminar» de Claude Code, con sello propio
//! de Kitsune): registra de forma determinista qué hizo el agente durante el
//! turno y si las ediciones quedaron verificadas.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::tools::canonical_tool_name;

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct EvidenceLedger {
    pub reads: usize,
    pub searches: usize,
    pub edits: usize,
    pub commands: usize,
    pub verifications_ok: usize,
    pub verifications_failed: usize,
    pub errors: usize,
    /// Ediciones realizadas después de la última verificación registrada.
    #[serde(default)]
    pub edits_since_verification: usize,
}

impl EvidenceLedger {
    fn record_verification(&mut self, is_error: bool) {
        self.edits_since_verification = 0;
        if is_error {
            self.verifications_failed += 1;
        } else {
            self.verifications_ok += 1;
        }
    }

    /// Observa una ejecución de herramienta y clasifica su aporte a la evidencia.
    pub fn observe(&mut self, tool: &str, arguments: &Value, is_error: bool) {
        if is_error {
            self.errors += 1;
        }
        let canonical = canonical_tool_name(tool);
        match canonical {
            "write" | "edit" => {
                if !is_error {
                    self.edits += 1;
                    self.edits_since_verification += 1;
                }
            }
            "read" => self.reads += 1,
            "list_dir" | "glob" | "grep" | "grep_search" | "bgrep" | "bfd" | "bsearch" => {
                self.searches += 1;
            }
            "shell" | "exec_shell" => {
                self.commands += 1;
                let command = arguments
                    .get("command")
                    .or_else(|| arguments.get("cmd"))
                    .and_then(|value| value.as_str())
                    .unwrap_or("");
                if looks_like_verification(command) {
                    self.record_verification(is_error);
                }
            }
            "blood_test" => self.record_verification(is_error),
            "pod" => {
                let action = arguments
                    .get("action")
                    .and_then(|value| value.as_str())
                    .unwrap_or("plan")
                    .trim()
                    .to_ascii_lowercase();
                if action == "check" {
                    self.record_verification(is_error);
                }
            }
            "blood_run" if !is_error => self.record_verification(false),
            "blood_run" => {}
            _ => {}
        }
    }

    /// ¿Hubo ediciones sin ninguna verificación posterior en el turno?
    pub fn requires_verification(&self) -> bool {
        self.edits_since_verification > 0
    }

    /// Estado legible del sello de evidencia.
    pub fn status(&self) -> &'static str {
        if self.edits == 0 && self.edits_since_verification == 0 {
            if self.verifications_failed > 0 {
                "verificación con fallos"
            } else {
                "sin cambios"
            }
        } else if self.edits_since_verification > 0 {
            "sin verificar"
        } else if self.verifications_failed > 0 {
            "verificación con fallos"
        } else if self.verifications_ok > 0 {
            "verificado"
        } else {
            "sin verificar"
        }
    }

    pub fn summary_line(&self) -> String {
        format!(
            "Evidencia: {} lectura(s), {} búsqueda(s), {} edición(es), {} comando(s), {} verificación(es) OK, {} fallo(s) · estado: {}",
            self.reads,
            self.searches,
            self.edits,
            self.commands,
            self.verifications_ok,
            self.verifications_failed,
            self.status()
        )
    }

    /// Instrucción correctiva que el harness inyecta si falta comprobación.
    pub fn verification_hint(&self) -> Option<String> {
        if !self.requires_verification() {
            return None;
        }
        Some(format!(
            "[Kitsune · Contrato de Evidencia] Se modificaron {} archivo(s) y no hay una verificación posterior registrada. Ejecuta ahora la comprobación relevante (tests, check, build o lint) con las herramientas disponibles, corrige los fallos si aparecen y luego resume el resultado. Si el proyecto no tiene una comprobación ejecutable, dilo explícitamente y explica la evidencia alternativa.",
            self.edits_since_verification.max(1)
        ))
    }
}

/// Heurística de comandos que suelen actuar como verificación en un proyecto.
/// Se analiza por tokens (no por subcadenas) para no confundir `git checkout` o
/// `echo latest` con `check`/`test`.
pub fn looks_like_verification(command: &str) -> bool {
    const KEYS: &[&str] = &[
        "test",
        "pytest",
        "vitest",
        "jest",
        "check",
        "clippy",
        "typecheck",
        "tsc",
        "lint",
        "build",
        "cargo",
        "make",
        "dotnet",
        "gradle",
        "ctest",
        "ruff",
        "npm",
        "pnpm",
        "yarn",
        "go",
    ];
    command
        .split(|c: char| c.is_whitespace() || matches!(c, ';' | '|' | '&' | '(' | ')' | ','))
        .filter_map(|token| {
            let token = token.trim_matches(|c| matches!(c, '"' | '\'' | '`')).trim();
            if token.is_empty() {
                return None;
            }
            let base = token.rsplit(['/', '\\']).next().unwrap_or(token);
            let base = base
                .strip_suffix(".exe")
                .or_else(|| base.strip_suffix(".cmd"))
                .or_else(|| base.strip_suffix(".bat"))
                .unwrap_or(base);
            Some(base.to_ascii_lowercase())
        })
        .any(|token| KEYS.iter().any(|key| token == *key))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn clasifica_ediciones_y_verificaciones() {
        let mut ledger = EvidenceLedger::default();
        ledger.observe("read", &json!({"path": "a.rs"}), false);
        ledger.observe("bgrep", &json!({"query": "fn"}), false);
        ledger.observe("edit", &json!({"path": "a.rs"}), false);
        assert_eq!(ledger.edits, 1);
        assert!(ledger.requires_verification());
        assert_eq!(ledger.status(), "sin verificar");
        assert!(ledger.verification_hint().is_some());

        ledger.observe("shell", &json!({"command": "cargo test"}), false);
        assert!(!ledger.requires_verification());
        assert_eq!(ledger.status(), "verificado");
        assert!(ledger.verification_hint().is_none());
        assert!(ledger.summary_line().contains("1 edición"));
    }

    #[test]
    fn verificacion_fallida_cuenta_como_intento() {
        let mut ledger = EvidenceLedger::default();
        ledger.observe("write", &json!({"path": "x"}), false);
        ledger.observe(
            "shell",
            &json!({"command": "cargo clippy -- -D warnings"}),
            true,
        );
        assert_eq!(ledger.verifications_failed, 1);
        assert!(!ledger.requires_verification());
        assert_eq!(ledger.status(), "verificación con fallos");
        assert_eq!(ledger.errors, 1);
    }

    #[test]
    fn solo_lectura_no_exige_verificacion() {
        let mut ledger = EvidenceLedger::default();
        ledger.observe("list_dir", &json!({"path": "."}), false);
        assert!(!ledger.requires_verification());
        assert_eq!(ledger.status(), "sin cambios");
    }

    #[test]
    fn pod_check_cuenta_como_verificacion_y_pod_plan_no() {
        let mut ledger = EvidenceLedger::default();
        ledger.observe("edit", &json!({"path": "a.rs"}), false);
        ledger.observe("pod", &json!({"action": "plan"}), false);
        assert!(ledger.requires_verification());
        ledger.observe("pod", &json!({"action": "check"}), false);
        assert!(!ledger.requires_verification());
        assert_eq!(ledger.verifications_ok, 1);
        assert_eq!(ledger.status(), "verificado");

        let mut failing = EvidenceLedger::default();
        failing.observe("write", &json!({"path": "b.rs"}), false);
        failing.observe("pod", &json!({"action": "check"}), true);
        assert_eq!(failing.verifications_failed, 1);
        assert_eq!(failing.status(), "verificación con fallos");
    }

    #[test]
    fn verificacion_por_tokens_no_por_subcadenas() {
        assert!(looks_like_verification("cargo test -p kitsune-core"));
        assert!(looks_like_verification(
            r"C:\Tools\cargo.exe clippy --all-targets"
        ));
        assert!(looks_like_verification("npm run build && pytest"));
        assert!(looks_like_verification("go test ./..."));
        assert!(!looks_like_verification("git checkout main"));
        assert!(!looks_like_verification("echo latest"));
        assert!(!looks_like_verification("rg testing src"));
        assert!(!looks_like_verification("cat src/build.rs"));
    }

    #[test]
    fn editar_despues_de_verificar_exige_nueva_verificacion() {
        let mut ledger = EvidenceLedger::default();
        ledger.observe("shell", &json!({"command": "cargo test"}), false);
        assert!(!ledger.requires_verification());
        ledger.observe("edit", &json!({"path": "a.rs"}), false);
        assert!(ledger.requires_verification());
        assert_eq!(ledger.status(), "sin verificar");
        ledger.observe("shell", &json!({"command": "cargo check"}), false);
        assert!(!ledger.requires_verification());
        assert_eq!(ledger.status(), "verificado");
        assert_eq!(ledger.verifications_ok, 2);
        // Un fallo posterior deja constancia de la verificación fallida.
        ledger.observe("edit", &json!({"path": "a.rs"}), false);
        ledger.observe("shell", &json!({"command": "cargo test"}), true);
        assert!(!ledger.requires_verification());
        assert_eq!(ledger.status(), "verificación con fallos");
        assert_eq!(ledger.edits_since_verification, 0);
    }
}
