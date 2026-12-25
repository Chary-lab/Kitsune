//! Modos de operación del agente: `Plan` (solo lectura) y `Code` (edición).
//!
//! Las capacidades de memoria persistente, plan de tareas y aprendizaje
//! (inspiradas en Hermes Agent) son funciones transversales del harness y
//! están disponibles en el modo Code; no constituyen un modo aparte.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AgentMode {
    /// Solo lectura: analiza, investiga y propone un plan sin modificar nada.
    Plan,
    /// Implementación normal con aprobaciones, `todo`, `memory` y checkpoints.
    #[default]
    Code,
}

impl AgentMode {
    /// Acepta nombres en inglés y español (también con acentos).
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "plan" | "planificar" | "planificacion" | "planificación" => Some(Self::Plan),
            "code" | "codigo" | "código" | "editar" | "edit" => Some(Self::Code),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::Code => "code",
        }
    }

    /// Etiqueta visible en la interfaz.
    pub fn label_es(self) -> &'static str {
        match self {
            Self::Plan => "Plan",
            Self::Code => "Código",
        }
    }

    /// Instrucciones que se añaden al prompt de sistema en este modo.
    pub fn instructions(self) -> &'static str {
        match self {
            Self::Plan => {
                "Modo PLAN: solo lectura. Investiga con las herramientas de lectura, \
                 detecta riesgos y entrega un plan concreto y ordenado. No modifiques \
                 archivos ni ejecutes comandos."
            }
            Self::Code => {
                "Modo CÓDIGO: implementa los cambios pedidos con las herramientas, \
                 respeta los permisos, mantén el plan con `todo` si la tarea es larga, \
                 guarda hechos duraderos con `memory` y verifica el resultado antes de \
                 terminar."
            }
        }
    }

    /// ¿El modo exige perfil de solo lectura?
    pub fn read_only(self) -> bool {
        matches!(self, Self::Plan)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parsea_nombres_en_ingles_y_espanol() {
        assert_eq!(AgentMode::parse("plan"), Some(AgentMode::Plan));
        assert_eq!(AgentMode::parse("código"), Some(AgentMode::Code));
        assert_eq!(AgentMode::parse("code"), Some(AgentMode::Code));
        assert_eq!(AgentMode::parse("hermes"), None);
        assert_eq!(AgentMode::default(), AgentMode::Code);
        assert!(AgentMode::Plan.read_only());
        assert!(!AgentMode::Code.read_only());
        assert!(AgentMode::Plan.instructions().contains("PLAN"));
        assert!(AgentMode::Code.instructions().contains("CÓDIGO"));
    }
}
