//! Guarda de bucle determinista y ledger de evidencia para la autoverificación.

use std::collections::{BTreeSet, HashMap};

use sha2::{Digest, Sha256};

use crate::agent::events::AgentMode;

/// Avisos de verificación que se reinyectan al modelo en un turno BUILD antes de
/// cerrarlo como `CompletedUnverified` (la primera respuesta final cuenta aparte,
/// así que el modelo tiene 1 + `MAX_VERIFY_NUDGES` oportunidades de verificar).
pub const MAX_VERIFY_NUDGES: u32 = 2;

/// Resultado de evaluar la evidencia pendiente al intentar cerrar el turno.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VerifyAction {
    /// No hay verificación pendiente (o el modo no la exige, p. ej. PLAN).
    Clear,
    /// Reinyectar el aviso de verificación y continuar el bucle.
    Nudge { attempt: u32, remaining: u32 },
    /// Se agotaron los intentos sin verificación en verde.
    Exhausted,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GuardVerdict {
    Proceed,
    /// Continúa, pero inyecta una advertencia breve al modelo.
    Warn(String),
    /// No ejecutar la herramienta: devolver error explicativo al modelo.
    Block(String),
    /// Terminar el turno con resumen.
    Stop(String),
}

#[derive(Clone, Debug, Default)]
pub struct LoopGuard {
    call_counts: HashMap<String, u32>,
    consecutive_errors: u32,
    steps_since_progress: u32,
}

impl LoopGuard {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset_turn(&mut self) {
        self.call_counts.clear();
        self.consecutive_errors = 0;
        self.steps_since_progress = 0;
    }

    pub fn fingerprint(name: &str, args: &serde_json::Value) -> String {
        let mut hasher = Sha256::new();
        hasher.update(name.as_bytes());
        hasher.update(b"\0");
        hasher.update(canonical_json(args).as_bytes());
        let digest = hasher.finalize();
        let mut out = String::with_capacity(digest.len() * 2);
        for byte in digest {
            use std::fmt::Write as _;
            let _ = write!(&mut out, "{byte:02x}");
        }
        out
    }

    /// Debe llamarse justo antes de ejecutar una herramienta.
    pub fn begin_call(&mut self, name: &str, args: &serde_json::Value) -> GuardVerdict {
        let key = Self::fingerprint(name, args);
        let count = self.call_counts.entry(key).or_insert(0);
        *count += 1;
        let short_args: String = args.to_string().chars().take(120).collect();
        match *count {
            1 => GuardVerdict::Proceed,
            2 => GuardVerdict::Warn(format!(
                "LoopGuard: ya ejecutaste {name} con los mismos argumentos ({short_args}). Si el resultado anterior no ayudó, cambia de estrategia (otra ruta, otro patrón o responde con lo que sabes)."
            )),
            n => GuardVerdict::Block(format!(
                "LoopGuard bloqueó una llamada repetida ({n}ª vez) a {name} con los mismos argumentos. No la ejecutes de nuevo: usa otro enfoque, otro rango/patrón, o explica el bloqueo al usuario."
            )),
        }
    }

    /// Actualiza el estado tras una ejecución. `progressed` indica si hubo avance real
    /// (lectura nueva, escritura, verificación o cambio de estado).
    pub fn record_result(&mut self, success: bool, progressed: bool) -> GuardVerdict {
        if success {
            self.consecutive_errors = 0;
        } else {
            self.consecutive_errors += 1;
        }
        if progressed {
            self.steps_since_progress = 0;
        } else {
            self.steps_since_progress += 1;
        }

        if self.consecutive_errors >= 6 {
            return GuardVerdict::Stop(format!(
                "LoopGuard: {} errores consecutivos de herramientas; deteniendo para evitar bucle.",
                self.consecutive_errors
            ));
        }
        if self.consecutive_errors == 4 {
            return GuardVerdict::Warn(format!(
                "LoopGuard: {} errores consecutivos. No repitas la misma llamada: lee el error, ajusta argumentos/ruta o explica el bloqueo.",
                self.consecutive_errors
            ));
        }
        if self.steps_since_progress >= 8 {
            return GuardVerdict::Stop(
                "LoopGuard: 8 pasos sin progreso nuevo; deteniendo y resumiendo el estado."
                    .to_string(),
            );
        }
        GuardVerdict::Proceed
    }
}

/// Serialización JSON canónica (claves de objeto ordenadas) independiente de la
/// feature `preserve_order` de serde_json que activan otras dependencias del grafo.
pub fn canonical_json(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = String::from("{");
            for (idx, key) in keys.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::Value::String((*key).clone()).to_string());
                out.push(':');
                out.push_str(&canonical_json(&map[*key]));
            }
            out.push('}');
            out
        }
        serde_json::Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(canonical_json).collect();
            format!("[{}]", parts.join(","))
        }
        other => other.to_string(),
    }
}

/// Archivos modificados pendientes de verificación.
#[derive(Clone, Debug, Default)]
pub struct EvidenceLedger {
    dirty: BTreeSet<String>,
}

impl EvidenceLedger {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset_turn(&mut self) {
        self.dirty.clear();
    }

    pub fn on_write(&mut self, path: &str) {
        self.dirty.insert(path.to_string());
    }

    /// Registra una verificación. Si pasa y `covered` es None, limpia todos los dirty;
    /// si `covered` tiene rutas, limpia solo esas.
    pub fn on_verify(&mut self, passed: bool, covered: Option<&[String]>) {
        if passed {
            match covered {
                None => {
                    self.dirty.clear();
                }
                Some(paths) => {
                    for path in paths {
                        self.dirty.remove(path);
                    }
                }
            }
        }
    }

    /// Evidencia cruda pendiente (archivos modificados sin verificación en verde).
    pub fn needs_verification(&self) -> bool {
        !self.dirty.is_empty()
    }

    /// En modo PLAN no se permiten escrituras, así que nunca se exige verificación;
    /// en BUILD sí mientras haya archivos sucios.
    pub fn requires_verification(&self, agent_mode: AgentMode) -> bool {
        agent_mode == AgentMode::Build && self.needs_verification()
    }

    /// Decide el siguiente paso al intentar cerrar el turno con `nudges_used`
    /// avisos ya reinyectados en este turno.
    pub fn verify_action(&self, agent_mode: AgentMode, nudges_used: u32) -> VerifyAction {
        if !self.requires_verification(agent_mode) {
            return VerifyAction::Clear;
        }
        if nudges_used < MAX_VERIFY_NUDGES {
            VerifyAction::Nudge {
                attempt: nudges_used + 1,
                remaining: MAX_VERIFY_NUDGES - nudges_used - 1,
            }
        } else {
            VerifyAction::Exhausted
        }
    }

    pub fn dirty_files(&self) -> Vec<String> {
        self.dirty.iter().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn bloquea_tercera_llamada_identica() {
        let mut g = LoopGuard::new();
        let args = json!({"pattern": "fn main"});
        assert_eq!(g.begin_call("blood_grep", &args), GuardVerdict::Proceed);
        assert!(matches!(
            g.begin_call("blood_grep", &args),
            GuardVerdict::Warn(_)
        ));
        assert!(matches!(
            g.begin_call("blood_grep", &args),
            GuardVerdict::Block(_)
        ));
        // Otros argumentos no se bloquean.
        assert_eq!(
            g.begin_call("blood_grep", &json!({"pattern": "struct Foo"})),
            GuardVerdict::Proceed
        );
    }

    #[test]
    fn errores_consecutivos_avisan_y_paran() {
        let mut g = LoopGuard::new();
        assert_eq!(g.record_result(false, false), GuardVerdict::Proceed);
        assert_eq!(g.record_result(false, false), GuardVerdict::Proceed);
        assert_eq!(g.record_result(false, false), GuardVerdict::Proceed);
        assert!(matches!(
            g.record_result(false, false),
            GuardVerdict::Warn(_)
        ));
        assert_eq!(g.record_result(false, false), GuardVerdict::Proceed);
        assert!(matches!(
            g.record_result(false, false),
            GuardVerdict::Stop(_)
        ));
    }

    #[test]
    fn ledger_limpia_dirty_solo_con_verificacion_ok() {
        let mut l = EvidenceLedger::new();
        l.on_write("src/a.rs");
        assert!(l.needs_verification());
        l.on_verify(false, None);
        assert!(l.needs_verification());
        l.on_verify(true, None);
        assert!(!l.needs_verification());
    }

    #[test]
    fn ledger_cobertura_parcial_solo_limpia_rutas_cubiertas() {
        let mut l = EvidenceLedger::new();
        l.on_write("src/a.rs");
        l.on_write("src/b.rs");
        let covered = vec!["src/a.rs".to_string()];
        l.on_verify(true, Some(&covered));
        assert_eq!(l.dirty_files(), vec!["src/b.rs".to_string()]);
        l.on_verify(true, Some(&[]));
        assert!(l.needs_verification());
        l.on_verify(false, None);
        assert!(l.needs_verification());
        l.on_verify(true, None);
        assert!(!l.needs_verification());
    }

    #[test]
    fn plan_nunca_exige_verificacion_y_build_reintenta_hasta_agotar() {
        let mut l = EvidenceLedger::new();
        // Sin cambios: no hay nada pendiente en ningún modo.
        assert_eq!(l.verify_action(AgentMode::Build, 0), VerifyAction::Clear);
        assert_eq!(l.verify_action(AgentMode::Plan, 0), VerifyAction::Clear);

        l.on_write("src/a.rs");
        assert!(l.needs_verification());
        assert!(l.requires_verification(AgentMode::Build));
        assert!(!l.requires_verification(AgentMode::Plan));
        assert_eq!(l.verify_action(AgentMode::Plan, 0), VerifyAction::Clear);

        // BUILD: secuencia de avisos y agotamiento.
        assert_eq!(
            l.verify_action(AgentMode::Build, 0),
            VerifyAction::Nudge {
                attempt: 1,
                remaining: MAX_VERIFY_NUDGES - 1
            }
        );
        for used in 1..MAX_VERIFY_NUDGES {
            assert!(matches!(
                l.verify_action(AgentMode::Build, used),
                VerifyAction::Nudge { attempt, .. } if attempt == used + 1
            ));
        }
        assert_eq!(
            l.verify_action(AgentMode::Build, MAX_VERIFY_NUDGES),
            VerifyAction::Exhausted
        );

        // Una verificación en verde limpia la evidencia y desactiva el bloqueo.
        l.on_verify(true, None);
        assert_eq!(
            l.verify_action(AgentMode::Build, MAX_VERIFY_NUDGES),
            VerifyAction::Clear
        );
    }

    #[test]
    fn fingerprint_es_canonico_y_reset_limpia_estado() {
        let a = json!({"b": 2, "a": {"y": [1, 2], "x": "hola"}});
        let b = json!({"a": {"x": "hola", "y": [1, 2]}, "b": 2});
        assert_eq!(
            LoopGuard::fingerprint("blood_map", &a),
            LoopGuard::fingerprint("blood_map", &b),
            "el orden de claves no debe alterar la huella"
        );
        assert_ne!(
            LoopGuard::fingerprint("blood_map", &a),
            LoopGuard::fingerprint("blood_grep", &a)
        );

        let mut g = LoopGuard::new();
        let args = json!({"pattern": "x"});
        let _ = g.begin_call("blood_grep", &args);
        let _ = g.begin_call("blood_grep", &args);
        let _ = g.begin_call("blood_grep", &args);
        for _ in 0..4 {
            let _ = g.record_result(false, false);
        }
        g.reset_turn();
        assert_eq!(
            g.begin_call("blood_grep", &args),
            GuardVerdict::Proceed,
            "reset_turn debe limpiar contadores de llamadas"
        );
        assert_eq!(
            g.record_result(false, false),
            GuardVerdict::Proceed,
            "reset_turn debe limpiar errores consecutivos"
        );
    }
}
