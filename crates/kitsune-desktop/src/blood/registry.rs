//! Registro único de herramientas: esquemas ultra-concisos para OpenAI y Anthropic,
//! orden determinista y huella SHA-256 para mantener estable el prefijo de caché.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

#[cfg(test)]
use sha2::{Digest, Sha256};

use crate::blood::compressor::estimate_tokens;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolCategory {
    ReadOnly,
    Mutating,
    Shell,
    Verify,
}

#[derive(Clone, Debug)]
pub struct ToolSpec {
    pub name: &'static str,
    pub description: &'static str,
    pub category: ToolCategory,
    pub parameters: serde_json::Value,
}

/// Catálogo base construido una sola vez (orden determinista para caché).
fn cached_specs() -> &'static [ToolSpec] {
    static SPECS: OnceLock<Vec<ToolSpec>> = OnceLock::new();
    SPECS.get_or_init(build_specs)
}

pub fn specs() -> Vec<ToolSpec> {
    cached_specs().to_vec()
}

fn build_specs() -> Vec<ToolSpec> {
    use serde_json::json;

    vec![
        ToolSpec {
            name: "blood_map",
            description: "AST map: outline, signatures, deps. Call before reading files.",
            category: ToolCategory::ReadOnly,
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Subdir or glob"},
                    "query": {"type": "string", "description": "Optional symbol filter"},
                    "limit": {"type": "integer", "description": "Max symbols (default 300)"}
                }
            }),
        },
        ToolSpec {
            name: "blood_grep",
            description: "Regex search (bgrep): path:line:text. Prefer over reading files.",
            category: ToolCategory::ReadOnly,
            parameters: json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string", "description": "Regex or literal"},
                    "path": {"type": "string", "description": "Dir or file"},
                    "glob": {"type": "string", "description": "e.g. *.rs"},
                    "literal": {"type": "boolean"},
                    "case_sensitive": {"type": "boolean"},
                    "limit": {"type": "integer", "description": "Max matches (default 40)"}
                },
                "required": ["pattern"]
            }),
        },
        ToolSpec {
            name: "blood_find",
            description: "Find files by glob with bfd, respecting ignores.",
            category: ToolCategory::ReadOnly,
            parameters: json!({
                "type": "object",
                "properties": {
                    "glob": {"type": "string", "description": "e.g. **/*.blood"},
                    "path": {"type": "string"},
                    "limit": {"type": "integer", "description": "Max results (default 80)"}
                }
            }),
        },
        ToolSpec {
            name: "blood_json",
            description: "Query or compact a JSON file with bjq.",
            category: ToolCategory::ReadOnly,
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "jq filter, e.g. .deps"},
                    "file": {"type": "string", "description": "JSON file path"}
                },
                "required": ["query", "file"]
            }),
        },
        ToolSpec {
            name: "read_file",
            description: "Read a line range of a file. Use small ranges.",
            category: ToolCategory::ReadOnly,
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "start_line": {"type": "integer", "description": "1-based (default 1)"},
                    "end_line": {"type": "integer", "description": "Inclusive (default start+249)"}
                },
                "required": ["path"]
            }),
        },
        ToolSpec {
            name: "edit_file",
            description: "Replace exact text; old_string must match once. Then verify.",
            category: ToolCategory::Mutating,
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "old_string": {"type": "string", "description": "Exact unique text"},
                    "new_string": {"type": "string", "description": "Replacement"},
                    "replace_all": {"type": "boolean", "description": "Replace every match"}
                },
                "required": ["path", "old_string", "new_string"]
            }),
        },
        ToolSpec {
            name: "write_file",
            description: "Create or overwrite a file with full content.",
            category: ToolCategory::Mutating,
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "content": {"type": "string"}
                },
                "required": ["path", "content"]
            }),
        },
        ToolSpec {
            name: "create_project",
            description: "Crea una carpeta de trabajo para un proyecto nuevo dentro del workspace actual (por defecto en la raíz del workspace) y devuelve su ruta relativa para usar en write_file/edit_file. Úsala solo cuando el usuario pida crear un proyecto o carpeta de trabajo nueva; no la uses para archivos sueltos.",
            category: ToolCategory::Mutating,
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "Nombre de la carpeta/proyecto; se sanea a slug kebab-case"},
                    "parent": {"type": "string", "description": "Subcarpeta relativa dentro del workspace donde crear el proyecto; por defecto la raíz"},
                    "description": {"type": "string", "description": "Breve descripción opcional; si se indica se guarda en README.md dentro de la carpeta"}
                },
                "required": ["name"]
            }),
        },
        ToolSpec {
            name: "exec_shell",
            description: "Run a shell command with timeout (cwd = workspace). On Windows it runs in Windows PowerShell 5.1 (powershell.exe): use PowerShell syntax (';' instead of '&&', 2>$null, New-Item -ItemType Directory -Force -Path for folders, Remove-Item -Recurse -Force for deletes). No bash heredocs ('<<') and no '||' operator on Windows (use ';' or an if block); to create files prefer write_file/edit_file or a PowerShell here-string (@'...'@). Common bash forms (mkdir -p, rm -rf, touch, export, 2>/dev/null, && chains) are normalized automatically, and UTF-8 output is handled automatically. Avoid other bash-only flags/syntax. For web servers, watch mode or any long-running process use `background: true`: it starts the command detached, redirects stdout/stderr to log files and returns the PID plus log paths (or, if it crashes immediately, returns the crash output so you can fix it). Then sleep briefly, verify the service really responds (e.g. `Invoke-WebRequest http://localhost:<port> -UseBasicParsing`) and read the logs if it fails. Never claim a server is running without checking its response and logs.",
            category: ToolCategory::Shell,
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string", "description": "Command to run. Windows: PowerShell syntax; Linux/macOS: sh -c."},
                    "timeout_ms": {"type": "integer", "description": "Default 120000, max 600000 (ignored with background: true)"},
                    "background": {"type": "boolean", "description": "Start detached in the background with stdout/stderr redirected to log files; returns PID and log paths, or the crash output if it exits immediately. Use for servers and long-running processes."}
                },
                "required": ["command"]
            }),
        },
        ToolSpec {
            name: "spawn_subagent",
            description: "Lanza sub-agentes en paralelo con rol General, Explorador o Tester y devuelve los hallazgos consolidados. General y Tester pueden editar y verificar en modo BUILD; Explorador es solo lectura. Todos los roles pueden investigar en internet con web_search y web_fetch (ideal para delegar investigación web en paralelo al Explorador). Agrupa hasta 6 tareas independientes en una sola llamada para paralelizar al máximo (cada tarea puede usar su propio rol). En modo PLAN solo se permite el rol explorer.",
            category: ToolCategory::ReadOnly,
            parameters: json!({
                "type": "object",
                "properties": {
                    "agent": {
                        "type": "string",
                        "enum": ["general", "explorer", "tester"],
                        "description": "Rol del sub-agente (por defecto explorer/explorador; en modo PLAN solo explorer)"
                    },
                    "tasks": {
                        "type": "array",
                        "description": "Hasta 6 tareas independientes ejecutadas en paralelo por sub-agentes",
                        "items": {
                            "type": "object",
                            "properties": {
                                "goal": {"type": "string", "description": "Objetivo concreto de la tarea: qué investigar, implementar o verificar"},
                                "path": {"type": "string", "description": "Subdirectorio o archivo opcional en el que centrar la búsqueda"},
                                "pattern": {"type": "string", "description": "Regex opcional para blood_grep dentro de la tarea"},
                                "agent": {
                                    "type": "string",
                                    "enum": ["general", "explorer", "tester"],
                                    "description": "Rol específico de esta tarea; sobrescribe el rol general de la llamada"
                                }
                            },
                            "required": ["goal"]
                        }
                    }
                },
                "required": ["tasks"]
            }),
        },
        ToolSpec {
            name: "question",
            description: "Ask the user a question to clarify requirements, confirm a plan, or resolve a decision. Provide 2-5 concise options when there are clear choices; the user can also type a custom answer. Use it before acting on ambiguous or high-impact decisions.",
            category: ToolCategory::ReadOnly,
            parameters: json!({
                "type": "object",
                "properties": {
                    "question": {"type": "string", "description": "Clear, concise question for the user"},
                    "header": {"type": "string", "description": "Short label (max ~30 chars)"},
                    "options": {
                        "type": "array",
                        "description": "Suggested choices (2-5 recommended; may be empty for open questions)",
                        "items": {
                            "type": "object",
                            "properties": {
                                "label": {"type": "string", "description": "Choice label"},
                                "description": {"type": "string", "description": "Optional short explanation"}
                            },
                            "required": ["label"]
                        }
                    }
                },
                "required": ["question"]
            }),
        },
        ToolSpec {
            name: "web_search",
            description: "Busca en internet (DuckDuckGo/Bing) y devuelve título, URL y resumen de los resultados. Úsala para información actual, documentación, APIs, errores o cualquier dato externo al workspace; luego usa web_fetch para leer la página más relevante y cita las URLs que uses.",
            category: ToolCategory::ReadOnly,
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Consulta de búsqueda"},
                    "max_results": {"type": "integer", "description": "Máximo de resultados (1-10, por defecto 5)"}
                },
                "required": ["query"]
            }),
        },
        ToolSpec {
            name: "web_fetch",
            description: "Descarga una URL pública http(s) y devuelve su contenido legible (HTML convertido a texto/Markdown, JSON formateado o texto plano). Bloquea localhost/redes privadas por seguridad. Úsala para leer documentación, APIs o páginas encontradas con web_search y cita la URL.",
            category: ToolCategory::ReadOnly,
            parameters: json!({
                "type": "object",
                "properties": {
                    "url": {"type": "string", "description": "URL http(s) pública a leer"},
                    "max_chars": {"type": "integer", "description": "Máximo de caracteres devueltos (por defecto 20000, máx. 60000)"}
                },
                "required": ["url"]
            }),
        },
        ToolSpec {
            name: "blood_verify",
            description: "Typecheck/test Blood or Rust after edits (requires Cargo.toml or package.blood). Run before final answer in Rust/Blood projects; for static HTML/CSS/JS or other projects validate with exec_shell instead.",
            category: ToolCategory::Verify,
            parameters: json!({
                "type": "object",
                "properties": {
                    "lang": {"type": "string", "enum": ["auto", "rust", "blood"]},
                    "mode": {"type": "string", "enum": ["check", "test"], "description": "Default check"},
                    "file": {"type": "string", "description": "Optional target file"},
                    "engine": {"type": "string", "enum": ["vm", "native"], "description": "Blood test engine"}
                }
            }),
        },
        ToolSpec {
            name: "blood_run",
            description: "Compile and run a Blood entry or .blood script.",
            category: ToolCategory::Verify,
            parameters: json!({
                "type": "object",
                "properties": {
                    "file": {"type": "string", "description": "Blood file or entry"},
                    "args": {"type": "string", "description": "Program args"}
                },
                "required": ["file"]
            }),
        },
        ToolSpec {
            name: "process_list",
            description: "Lista los procesos en segundo plano (background: true) con estado vivo/muerto, PID, comando y rutas de log. Solo lectura; no mata nada.",
            category: ToolCategory::ReadOnly,
            parameters: json!({
                "type": "object",
                "properties": {}
            }),
        },
        ToolSpec {
            name: "process_kill",
            description: "Mata el árbol de un proceso en segundo plano registrado por PID (taskkill /T /F en Windows) y lo elimina del registro. Devuelve el resultado de la operación.",
            category: ToolCategory::Shell,
            parameters: json!({
                "type": "object",
                "properties": {
                    "pid": {"type": "integer", "description": "PID del proceso en segundo plano a matar"}
                },
                "required": ["pid"]
            }),
        },
        ToolSpec {
            name: "skill",
            description: "Skills del proyecto/globales: action 'list' (índice nombre+descripción+cuándo usar) o 'load' (carga el SKILL.md completo por nombre). Carga solo las skills que necesites.",
            category: ToolCategory::ReadOnly,
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["list", "load"], "description": "list o load"},
                    "name": {"type": "string", "description": "Nombre de la skill (requerido para load)"}
                },
                "required": ["action"]
            }),
        },
        ToolSpec {
            name: "memory",
            description: "Memoria persistente (proyecto/global/usuario): 'list', 'search', 'add' (hecho duradero y reutilizable), 'forget' (por id). No guardes secretos ni datos efímeros; el usuario puede revisar/borrar.",
            category: ToolCategory::Mutating,
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["list", "search", "add", "forget"]},
                    "scope": {"type": "string", "enum": ["proyecto", "global", "usuario"], "description": "Ámbito (por defecto proyecto)"},
                    "text": {"type": "string"},
                    "query": {"type": "string"},
                    "id": {"type": "string"}
                },
                "required": ["action"]
            }),
        },
        ToolSpec {
            name: "propose_learning",
            description: "Propone (sin aplicar) una skill o un recuerdo duradero para que el usuario lo apruebe en Ajustes → Memoria y aprendizaje. Úsalo al cerrar una tarea resuelta con un procedimiento reutilizable o un hecho estable. No propongas secretos ni datos efímeros.",
            category: ToolCategory::Mutating,
            parameters: json!({
                "type": "object",
                "properties": {
                    "kind": {"type": "string", "enum": ["skill", "memory"]},
                    "name": {"type": "string", "description": "Nombre corto en slug (a-z0-9-)"},
                    "description": {"type": "string"},
                    "when_to_use": {"type": "string"},
                    "body": {"type": "string", "description": "Contenido completo (markdown) de la skill o el recuerdo"},
                    "scope": {"type": "string", "enum": ["proyecto", "global"]}
                },
                "required": ["kind", "name", "description"]
            }),
        },
    ]
}

pub fn category_of(name: &str) -> ToolCategory {
    // Lookup O(1) sin reconstruir los esquemas JSON (se invoca en cada tool call).
    match name {
        "blood_map" | "blood_grep" | "blood_find" | "blood_json" | "read_file" | "process_list"
        | "spawn_subagent" | "question" | "skill" | "web_search" | "web_fetch" => {
            ToolCategory::ReadOnly
        }
        "edit_file" | "write_file" | "create_project" | "memory" | "propose_learning" => {
            ToolCategory::Mutating
        }
        "exec_shell" | "process_kill" => ToolCategory::Shell,
        "blood_verify" | "blood_run" => ToolCategory::Verify,
        _ => ToolCategory::Shell,
    }
}

pub fn is_read_only(name: &str) -> bool {
    category_of(name) == ToolCategory::ReadOnly
}

fn cached_openai_tools() -> &'static Vec<serde_json::Value> {
    static OPENAI_TOOLS: OnceLock<Vec<serde_json::Value>> = OnceLock::new();
    OPENAI_TOOLS.get_or_init(|| {
        cached_specs()
            .iter()
            .map(|spec| {
                serde_json::json!({
                    "type": "function",
                    "function": {
                        "name": spec.name,
                        "description": spec.description,
                        "parameters": spec.parameters,
                    }
                })
            })
            .collect()
    })
}

/// Herramientas en formato OpenAI Chat Completions (`tools`).
pub fn openai_tools() -> Vec<serde_json::Value> {
    cached_openai_tools().clone()
}

fn cached_anthropic_tools() -> &'static Vec<serde_json::Value> {
    static ANTHROPIC_TOOLS: OnceLock<Vec<serde_json::Value>> = OnceLock::new();
    ANTHROPIC_TOOLS.get_or_init(|| {
        let mut tools: Vec<serde_json::Value> = cached_specs()
            .iter()
            .map(|spec| {
                serde_json::json!({
                    "name": spec.name,
                    "description": spec.description,
                    "input_schema": spec.parameters,
                })
            })
            .collect();
        // Breakpoint de caché en la última definición de herramienta (prefijo estable).
        if let Some(last) = tools.last_mut()
            && let Some(obj) = last.as_object_mut()
        {
            obj.insert(
                "cache_control".to_string(),
                serde_json::json!({"type": "ephemeral"}),
            );
        }
        tools
    })
}

/// Herramientas en formato Anthropic Messages (`tools`).
pub fn anthropic_tools() -> Vec<serde_json::Value> {
    cached_anthropic_tools().clone()
}

/// Huella estable del catálogo de herramientas (para tests de determinismo).
#[cfg(test)]
pub fn schema_fingerprint() -> String {
    let mut hasher = Sha256::new();
    for tool in openai_tools() {
        hasher.update(tool.to_string().as_bytes());
        hasher.update(b"\0");
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Estimación del coste fijo en tokens de las definiciones de herramientas.
pub fn tools_token_estimate(anthropic: bool) -> usize {
    static OPENAI: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    static ANTHROPIC: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    if anthropic {
        *ANTHROPIC.get_or_init(|| {
            let json = serde_json::Value::Array(cached_anthropic_tools().clone()).to_string();
            estimate_tokens(&json) + 24
        })
    } else {
        *OPENAI.get_or_init(|| {
            let json = serde_json::Value::Array(cached_openai_tools().clone()).to_string();
            estimate_tokens(&json) + 16
        })
    }
}

/// Estimación del coste en tokens de las herramientas que se enviarán realmente:
/// catálogo base cacheado menos las herramientas deshabilitadas. El resultado se
/// memoiza por `(anthropic, conjunto ordenado de nombres)`.
pub fn tools_token_estimate_for(anthropic: bool, disabled_tools: &[String]) -> usize {
    let mut names: Vec<&str> = disabled_tools
        .iter()
        .map(String::as_str)
        .filter(|name| !name.is_empty())
        .collect();
    if names.is_empty() {
        return tools_token_estimate(anthropic);
    }
    names.sort_unstable();
    names.dedup();
    let key = (anthropic, names.join("\n"));
    static CACHE: OnceLock<Mutex<HashMap<(bool, String), usize>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock()
        && let Some(&cached) = guard.get(&key)
    {
        return cached;
    }
    let estimate = if anthropic {
        let filtered: Vec<serde_json::Value> = cached_anthropic_tools()
            .iter()
            .filter(|tool| {
                let name = tool.get("name").and_then(|v| v.as_str()).unwrap_or("");
                names.binary_search(&name).is_err()
            })
            .cloned()
            .collect();
        let json = serde_json::Value::Array(filtered).to_string();
        estimate_tokens(&json) + 24
    } else {
        let filtered: Vec<serde_json::Value> = cached_openai_tools()
            .iter()
            .filter(|tool| {
                let name = tool
                    .pointer("/function/name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                names.binary_search(&name).is_err()
            })
            .cloned()
            .collect();
        let json = serde_json::Value::Array(filtered).to_string();
        estimate_tokens(&json) + 16
    };
    if let Ok(mut guard) = cache.lock() {
        guard.insert(key, estimate);
    }
    estimate
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spawn_subagent_expuesto_en_esquemas_openai_y_anthropic() {
        let openai = openai_tools();
        let spawn = openai
            .iter()
            .find(|tool| {
                tool.pointer("/function/name").and_then(|v| v.as_str()) == Some("spawn_subagent")
            })
            .expect("spawn_subagent debe estar en las tools OpenAI");
        let props = spawn
            .pointer("/function/parameters/properties")
            .expect("propiedades de spawn_subagent");
        assert!(
            props.get("agent").is_some(),
            "debe aceptar rol global `agent`"
        );
        let roles = props
            .pointer("/agent/enum")
            .and_then(|v| v.as_array())
            .expect("enum de roles");
        let roles: Vec<&str> = roles.iter().filter_map(|v| v.as_str()).collect();
        assert_eq!(roles, vec!["general", "explorer", "tester"]);
        let task_props = props
            .pointer("/tasks/items/properties")
            .expect("propiedades de cada tarea");
        assert!(task_props.get("goal").is_some());
        assert!(task_props.get("path").is_some());
        assert!(task_props.get("pattern").is_some());
        let required = spawn
            .pointer("/function/parameters/required")
            .and_then(|v| v.as_array())
            .expect("required");
        assert!(required.iter().any(|v| v.as_str() == Some("tasks")));

        let anthropic = anthropic_tools();
        assert!(
            anthropic
                .iter()
                .any(|tool| tool.get("name").and_then(|v| v.as_str()) == Some("spawn_subagent")),
            "spawn_subagent debe estar también en Anthropic"
        );
        assert!(is_read_only("spawn_subagent"));
        assert_eq!(category_of("spawn_subagent"), ToolCategory::ReadOnly);
    }

    #[test]
    fn catalogo_estable_y_conciso() {
        let a = schema_fingerprint();
        let b = schema_fingerprint();
        assert_eq!(a, b);
        let names: Vec<&str> = specs().iter().map(|s| s.name).collect();
        for expected in [
            "blood_map",
            "blood_grep",
            "blood_find",
            "read_file",
            "edit_file",
            "write_file",
            "create_project",
            "exec_shell",
            "blood_verify",
            "web_search",
            "web_fetch",
            "question",
            "skill",
            "memory",
            "propose_learning",
            "process_list",
            "process_kill",
        ] {
            assert!(names.contains(&expected), "falta {expected}");
        }
        // Orden determinista: las herramientas de aprendizaje van al final.
        assert_eq!(names.len(), 20);
        assert!(names.ends_with(&["skill", "memory", "propose_learning"]));
        let tokens = tools_token_estimate(false);
        assert!(tokens > 100 && tokens < 4500, "tokens de tools: {tokens}");
        // La categoría rápida debe coincidir con la declarada en los esquemas.
        for spec in specs() {
            assert_eq!(category_of(spec.name), spec.category, "{}", spec.name);
            assert_eq!(
                is_read_only(spec.name),
                spec.category == ToolCategory::ReadOnly
            );
        }
        assert_eq!(ToolCategory::Shell, category_of("desconocida"));
    }

    #[test]
    fn estimacion_por_herramientas_deshabilitadas() {
        for anthropic in [false, true] {
            let base = tools_token_estimate(anthropic);
            assert_eq!(tools_token_estimate_for(anthropic, &[]), base);
            assert_eq!(
                tools_token_estimate_for(anthropic, &["herramienta_inexistente".to_string()]),
                base
            );
            let sin_mapa = tools_token_estimate_for(anthropic, &["blood_map".to_string()]);
            assert!(
                sin_mapa < base,
                "deshabilitar blood_map debe reducir la estimación ({sin_mapa} vs {base})"
            );
            assert!(sin_mapa > 0);
            assert_eq!(
                sin_mapa,
                tools_token_estimate_for(
                    anthropic,
                    &["blood_map".to_string(), "blood_map".to_string()]
                )
            );
        }
    }
}
