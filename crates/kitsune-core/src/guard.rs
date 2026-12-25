//! Guarda de bucle del harness: detecta repeticiones exactas de una misma
//! herramienta y rachas de errores consecutivos dentro de un turno, y devuelve
//! una corrección breve para que el modelo cambie de estrategia en lugar de
//! quemar iteraciones. Es determinista y no gasta tokens de más: como máximo
//! avisa una vez por firma repetida y una vez por racha de errores.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use crate::tools::canonical_tool_name;

pub const DEFAULT_REPEAT_LIMIT: usize = 3;
pub const DEFAULT_ERROR_LIMIT: usize = 3;

/// Prefijo estable de los avisos de la guarda (útil para tests y handoff).
pub const GUARD_MARKER: &str = "[Kitsune · Guarda de bucle]";

/// Vigilante del bucle agéntico para un turno.
#[derive(Debug, Clone)]
pub struct LoopGuard {
    enabled: bool,
    repeat_limit: usize,
    error_limit: usize,
    seen: HashMap<(String, String), usize>,
    nudged: HashSet<(String, String)>,
    consecutive_errors: usize,
    error_nudged_in_streak: bool,
    nudges: usize,
    /// El modelo ignoró un aviso y siguió repitiendo/fallando: conviene forzar
    /// el cierre del turno con un resumen en lugar de gastar más iteraciones.
    stalled: bool,
}

impl Default for LoopGuard {
    fn default() -> Self {
        Self::new(DEFAULT_REPEAT_LIMIT, DEFAULT_ERROR_LIMIT)
    }
}

impl LoopGuard {
    /// Crea una guarda con umbrales explícitos (mínimo 2 en ambos).
    pub fn new(repeat_limit: usize, error_limit: usize) -> Self {
        Self {
            enabled: true,
            repeat_limit: repeat_limit.max(2),
            error_limit: error_limit.max(2),
            seen: HashMap::new(),
            nudged: HashSet::new(),
            consecutive_errors: 0,
            error_nudged_in_streak: false,
            nudges: 0,
            stalled: false,
        }
    }

    /// Guarda desactivada (no emite avisos).
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            ..Self::new(DEFAULT_REPEAT_LIMIT, DEFAULT_ERROR_LIMIT)
        }
    }

    /// Lee `KITSUNE_LOOP_GUARD` (0/false/off desactiva),
    /// `KITSUNE_LOOP_REPEAT_LIMIT` y `KITSUNE_LOOP_ERROR_LIMIT` (2..=8).
    pub fn from_env() -> Self {
        let disabled = std::env::var("KITSUNE_LOOP_GUARD")
            .map(|value| {
                matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "0" | "false" | "no" | "off"
                )
            })
            .unwrap_or(false);
        if disabled {
            return Self::disabled();
        }
        let env_limit = |key: &str, default: usize| {
            std::env::var(key)
                .ok()
                .and_then(|value| value.trim().parse::<usize>().ok())
                .map(|value| value.clamp(2, 8))
                .unwrap_or(default)
        };
        Self::new(
            env_limit("KITSUNE_LOOP_REPEAT_LIMIT", DEFAULT_REPEAT_LIMIT),
            env_limit("KITSUNE_LOOP_ERROR_LIMIT", DEFAULT_ERROR_LIMIT),
        )
    }

    /// Observa una ejecución de herramienta ya completada. Devuelve `Some(aviso)`
    /// si procede inyectar una corrección antes de la siguiente llamada al LLM.
    pub fn observe(&mut self, tool: &str, arguments: &Value, is_error: bool) -> Option<String> {
        if !self.enabled {
            return None;
        }
        let mut parts: Vec<String> = Vec::new();
        if is_error {
            self.consecutive_errors += 1;
            if self.consecutive_errors >= self.error_limit && !self.error_nudged_in_streak {
                self.error_nudged_in_streak = true;
                parts.push(format!(
                    "Llevas {} herramientas seguidas con error en este turno. Lee el error real del último resultado, corrige la causa o cambia de enfoque; no repitas la misma llamada a ciegas. Si el bloqueo depende del usuario o del entorno, dilo con evidencia y propón el siguiente paso concreto.",
                    self.consecutive_errors
                ));
            } else if self.error_nudged_in_streak && self.consecutive_errors >= self.error_limit + 2
            {
                self.stalled = true;
            }
        } else {
            self.consecutive_errors = 0;
            self.error_nudged_in_streak = false;
        }

        let canonical = canonical_tool_name(tool).to_string();
        let signature = (canonical.clone(), canonical_arguments(arguments));
        let count = {
            let entry = self.seen.entry(signature.clone()).or_insert(0);
            *entry += 1;
            *entry
        };
        if count >= self.repeat_limit && self.nudged.insert(signature.clone()) {
            parts.push(format!(
                "Has ejecutado `{canonical}` con los mismos argumentos {count} veces en este turno. Revisa el resultado que ya tienes, no repitas la misma llamada y cambia de estrategia o explica el bloqueo con evidencia."
            ));
        } else if count >= self.repeat_limit + 2 && self.nudged.contains(&signature) {
            // Ignoró el aviso y siguió repitiendo la misma llamada.
            self.stalled = true;
        }

        if parts.is_empty() {
            return None;
        }
        self.nudges += 1;
        Some(format!("{GUARD_MARKER} {}", parts.join(" ")))
    }

    /// Número de avisos emitidos en el turno.
    pub fn nudges(&self) -> usize {
        self.nudges
    }

    /// Errores consecutivos observados en la racha actual.
    pub fn consecutive_errors(&self) -> usize {
        self.consecutive_errors
    }

    /// El modelo ignoró un aviso de la guarda y sigue en bucle: el agente debe
    /// cerrar el turno pidiendo un resumen en lugar de seguir iterando.
    pub fn should_stop(&self) -> bool {
        self.stalled
    }
}

/// Serialización canónica de los argumentos (`serde_json` ordena las claves de
/// los objetos, así que dos llamadas equivalentes producen la misma firma).
pub fn canonical_arguments(arguments: &Value) -> String {
    match arguments {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = String::from("{");
            for (idx, key) in keys.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String((*key).clone()).to_string());
                out.push(':');
                out.push_str(&canonical_arguments(&map[*key]));
            }
            out.push('}');
            out
        }
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(canonical_arguments).collect();
            format!("[{}]", parts.join(","))
        }
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn repeticion_exacta_avisa_una_sola_vez() {
        let mut guard = LoopGuard::new(3, 3);
        let args = json!({"path": "a.rs", "limit": 20});
        assert!(guard.observe("read", &args, false).is_none());
        assert!(guard.observe("read", &args, false).is_none());
        let hint = guard.observe("read", &args, false).expect("tercer intento");
        assert!(hint.starts_with(GUARD_MARKER));
        assert!(hint.contains("`read`"));
        assert!(hint.contains("3 veces"));
        assert_eq!(guard.nudges(), 1);
        // Una cuarta repetición no vuelve a avisar.
        assert!(guard.observe("read", &args, false).is_none());
        assert_eq!(guard.nudges(), 1);
    }

    #[test]
    fn argumentos_distintos_o_alias_no_disparan_repeticion() {
        let mut guard = LoopGuard::new(3, 3);
        assert!(guard
            .observe("read", &json!({"path": "b.rs"}), false)
            .is_none());
        // Mismo objeto con las claves en otro orden: misma firma canónica.
        assert!(guard
            .observe("read", &json!({"path": "a.rs", "limit": 20}), false)
            .is_none());
        assert!(guard
            .observe("read", &json!({"limit": 20, "path": "a.rs"}), false)
            .is_none());
        // `read_file` es alias de `read`: con los mismos args cuenta como la 3.ª.
        let hint = guard
            .observe("read_file", &json!({"limit": 20, "path": "a.rs"}), false)
            .expect("alias canónico");
        assert!(hint.contains("`read`"));
    }

    #[test]
    fn racha_de_errores_avisa_una_vez_y_se_reinicia_con_exito() {
        let mut guard = LoopGuard::new(8, 3);
        assert!(guard
            .observe("read", &json!({"path": "x1"}), true)
            .is_none());
        assert!(guard
            .observe("read", &json!({"path": "x2"}), true)
            .is_none());
        let hint = guard
            .observe("read", &json!({"path": "x3"}), true)
            .expect("tercer error");
        assert!(hint.contains("3 herramientas seguidas con error"));
        assert!(guard
            .observe("read", &json!({"path": "x4"}), true)
            .is_none());
        assert_eq!(guard.consecutive_errors(), 4);
        // Un éxito reinicia la racha y permite avisar de una nueva.
        assert!(guard
            .observe("read", &json!({"path": "x5"}), false)
            .is_none());
        assert_eq!(guard.consecutive_errors(), 0);
        for index in 0..2 {
            assert!(guard
                .observe("read", &json!({"path": format!("y{index}")}), true)
                .is_none());
        }
        let second = guard
            .observe("read", &json!({"path": "y2"}), true)
            .expect("nueva racha");
        assert!(second.contains("3 herramientas seguidas con error"));
    }

    #[test]
    fn detecta_estancamiento_si_se_ignora_el_aviso() {
        let mut guard = LoopGuard::new(3, 8);
        let args = json!({"path": "loop.rs"});
        for _ in 0..3 {
            let _ = guard.observe("read", &args, false);
        }
        assert_eq!(guard.nudges(), 1);
        assert!(!guard.should_stop());
        // Dos repeticiones más tras el aviso: bucle confirmado.
        let _ = guard.observe("read", &args, false);
        assert!(!guard.should_stop());
        let _ = guard.observe("read", &args, false);
        assert!(guard.should_stop());
        // Una racha de errores que ignora el aviso también estanca.
        let mut errors = LoopGuard::new(8, 3);
        for index in 0..5 {
            let _ = errors.observe("read", &json!({"path": format!("f{index}")}), true);
        }
        assert_eq!(errors.nudges(), 1);
        assert!(errors.should_stop());
    }

    #[test]
    fn desactivada_no_emite_avisos() {
        let mut guard = LoopGuard::disabled();
        for _ in 0..5 {
            assert!(guard
                .observe("read", &json!({"path": "a.rs"}), true)
                .is_none());
        }
        assert_eq!(guard.nudges(), 0);
    }
}
