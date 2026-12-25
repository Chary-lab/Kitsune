//! Herramientas externas MCP/LSP como tool-calls del agente (H5).
//!
//! Al iniciar un turno, `ExternalTools::from_root` arranca los servidores
//! habilitados de `.kitsune/mcp.json` y `.kitsune/lsp.json`, publica sus
//! herramientas con nombres seguros (`mcp__servidor__tool`,
//! `lsp__servidor__hover|definition|diagnostics`) y las ejecuta bajo la misma
//! política de permisos que el resto (`Ask` por defecto; `--full-access`
//! permite salvo salvaguardas).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::lsp::{self, LspClient, StdioLspTransport};
use crate::mcp::{self, McpClient, StdioTransport};
use crate::tools::fs::validate_path;
use crate::{ContentBlock, ToolMeta, ToolOutput};

/// Definición de una herramienta externa para el modelo.
#[derive(Debug, Clone, PartialEq)]
pub struct ExternalTool {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

/// Origen de una herramienta externa.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExternalRoute {
    Mcp { server: String, tool: String },
    Lsp { server: String, operation: String },
}

/// Backend de herramientas externas (inyectable en tests).
pub trait ExternalBackend {
    fn tools(&self) -> Vec<ExternalTool>;
    fn call(&mut self, name: &str, arguments: &Value) -> Result<ToolOutput, String>;
}

/// Convierte un texto libre en un componente de nombre de herramienta
/// (`[a-z0-9_-]`), válido para el tool-calling.
pub fn sanitize_tool_component(text: &str) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        out.push('_');
    }
    out
}

fn short_hash(text: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    format!("{:x}", hasher.finalize())[..6].to_string()
}

/// Nombre de herramienta `prefijo__servidor__tool` (≤ 64 caracteres; si no
/// cabe, se recorta y se añade un hash estable).
pub fn external_tool_name(prefix: &str, server: &str, tool: &str) -> String {
    let full = format!(
        "{prefix}__{}__{}",
        sanitize_tool_component(server),
        sanitize_tool_component(tool)
    );
    if full.len() <= 64 {
        full
    } else {
        let hash = short_hash(&full);
        let keep = 64 - hash.len() - 1;
        format!("{}_{}", full.chars().take(keep).collect::<String>(), hash)
    }
}

fn tool_output(text: String, backend: String, is_error: bool, extra: Value) -> ToolOutput {
    ToolOutput {
        content: vec![ContentBlock::Text { text: text.clone() }],
        is_error,
        metadata: ToolMeta {
            backend,
            truncated: false,
            bytes_out: text.len() as u64,
            duration_ms: 0,
            extra,
        },
    }
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        let mut short: String = text.chars().take(max).collect();
        short.push('…');
        short
    }
}

struct McpSession {
    server: String,
    client: McpClient<StdioTransport>,
}

struct LspSession {
    server: String,
    language: String,
    client: LspClient<StdioLspTransport>,
    opened: HashSet<String>,
}

/// Conjunto de herramientas MCP/LSP activas para un turno.
pub struct ExternalTools {
    tools: Vec<ExternalTool>,
    routes: HashMap<String, ExternalRoute>,
    mcp: Vec<McpSession>,
    lsp: Vec<LspSession>,
    root: PathBuf,
    errors: Vec<String>,
}

impl ExternalTools {
    /// Arranca los servidores habilitados del proyecto y publica sus tools.
    /// Los servidores que fallan se omiten y su error queda en `errors()`.
    pub fn from_root(root: &Path) -> Self {
        let mut result = Self {
            tools: Vec::new(),
            routes: HashMap::new(),
            mcp: Vec::new(),
            lsp: Vec::new(),
            root: root.to_path_buf(),
            errors: Vec::new(),
        };

        for config in mcp::load_mcp_config(root)
            .into_iter()
            .filter(|server| server.enabled)
        {
            let started = StdioTransport::spawn(&config, root).and_then(|transport| {
                let mut client = McpClient::new(transport);
                client.initialize()?;
                Ok(client)
            });
            let mut client = match started {
                Ok(client) => client,
                Err(error) => {
                    result.errors.push(format!("mcp {}: {error}", config.name));
                    continue;
                }
            };
            match client.list_tools() {
                Ok(remote_tools) => {
                    for remote in remote_tools {
                        let name = external_tool_name("mcp", &config.name, &remote.name);
                        if result.routes.contains_key(&name) {
                            continue;
                        }
                        let description = if remote.description.trim().is_empty() {
                            format!(
                                "Herramienta MCP '{}' del servidor '{}'.",
                                remote.name, config.name
                            )
                        } else {
                            truncate(remote.description.trim(), 150)
                        };
                        result.tools.push(ExternalTool {
                            name: name.clone(),
                            description: format!("{description} (MCP {})", config.name),
                            parameters: mcp::normalize_input_schema(&remote.input_schema),
                        });
                        result.routes.insert(
                            name,
                            ExternalRoute::Mcp {
                                server: config.name.clone(),
                                tool: remote.name,
                            },
                        );
                    }
                    result.mcp.push(McpSession {
                        server: config.name,
                        client,
                    });
                }
                Err(error) => result.errors.push(format!("mcp {}: {error}", config.name)),
            }
        }

        for config in lsp::load_lsp_config(root)
            .into_iter()
            .filter(|server| server.enabled)
        {
            let started = StdioLspTransport::spawn(&config, root).and_then(|transport| {
                let mut client = LspClient::new(transport);
                let init = client.initialize(root)?;
                Ok((client, init))
            });
            let (client, init) = match started {
                Ok(pair) => pair,
                Err(error) => {
                    result.errors.push(format!("lsp {}: {error}", config.name));
                    continue;
                }
            };
            let capabilities = init.get("capabilities").cloned().unwrap_or(Value::Null);
            let supports = |key: &str| {
                capabilities
                    .get(key)
                    .map(|value| !value.is_null() && *value != Value::Bool(false))
                    .unwrap_or(true)
            };
            let parameters = || {
                json!({
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "description": "Archivo del workspace"},
                        "line": {"type": "integer", "description": "Línea 0-based"},
                        "character": {"type": "integer", "description": "Columna 0-based"}
                    },
                    "required": ["path"]
                })
            };
            for (operation, description, enabled) in [
                (
                    "hover",
                    "Muestra información de hover/tipos en una posición del archivo (LSP).",
                    supports("hoverProvider"),
                ),
                (
                    "definition",
                    "Va a la definición de un símbolo en una posición del archivo (LSP).",
                    supports("definitionProvider"),
                ),
                (
                    "diagnostics",
                    "Devuelve los diagnósticos publicados por el servidor LSP para un archivo.",
                    true,
                ),
            ] {
                if !enabled {
                    continue;
                }
                let name = external_tool_name("lsp", &config.name, operation);
                if result.routes.contains_key(&name) {
                    continue;
                }
                result.tools.push(ExternalTool {
                    name: name.clone(),
                    description: format!(
                        "{description} (LSP {}, {})",
                        config.name, config.language
                    ),
                    parameters: parameters(),
                });
                result.routes.insert(
                    name,
                    ExternalRoute::Lsp {
                        server: config.name.clone(),
                        operation: operation.to_string(),
                    },
                );
            }
            result.lsp.push(LspSession {
                server: config.name,
                language: config.language,
                client,
                opened: HashSet::new(),
            });
        }

        result
    }

    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    pub fn errors(&self) -> &[String] {
        &self.errors
    }
}

impl ExternalBackend for ExternalTools {
    fn tools(&self) -> Vec<ExternalTool> {
        self.tools.clone()
    }

    fn call(&mut self, name: &str, arguments: &Value) -> Result<ToolOutput, String> {
        let route = self
            .routes
            .get(name)
            .cloned()
            .ok_or_else(|| format!("herramienta externa desconocida: {name}"))?;
        match route {
            ExternalRoute::Mcp { server, tool } => {
                let session = self
                    .mcp
                    .iter_mut()
                    .find(|session| session.server == server)
                    .ok_or_else(|| format!("servidor MCP '{server}' no activo"))?;
                let result = session.client.call_tool(&tool, arguments.clone())?;
                let (text, is_error) = mcp::format_tool_result(&result);
                Ok(tool_output(
                    truncate(&text, 65_536),
                    format!("mcp:{server}:{tool}"),
                    is_error,
                    json!({"server": server, "tool": tool}),
                ))
            }
            ExternalRoute::Lsp { server, operation } => {
                let raw_path = arguments
                    .get("path")
                    .and_then(|value| value.as_str())
                    .ok_or_else(|| "falta 'path'".to_string())?;
                let path = validate_path(&self.root, raw_path, true).map_err(|e| e.message)?;
                let session = self
                    .lsp
                    .iter_mut()
                    .find(|session| session.server == server)
                    .ok_or_else(|| format!("servidor LSP '{server}' no activo"))?;
                let uri = lsp::path_to_uri(&path);
                if !session.opened.contains(&uri) {
                    let text = std::fs::read_to_string(&path)
                        .map_err(|error| format!("no se pudo leer {raw_path}: {error}"))?;
                    session.client.did_open(&path, &session.language, &text)?;
                    session.opened.insert(uri.clone());
                }
                match operation.as_str() {
                    "hover" | "definition" => {
                        let line = arguments
                            .get("line")
                            .and_then(|value| value.as_u64())
                            .unwrap_or(0) as u32;
                        let character = arguments
                            .get("character")
                            .and_then(|value| value.as_u64())
                            .unwrap_or(0) as u32;
                        let result = if operation == "hover" {
                            session.client.hover(&uri, line, character)?
                        } else {
                            session.client.definition(&uri, line, character)?
                        };
                        let rendered = if result.is_null() {
                            "Sin resultado.".to_string()
                        } else {
                            serde_json::to_string_pretty(&result)
                                .unwrap_or_else(|_| result.to_string())
                        };
                        Ok(tool_output(
                            truncate(&rendered, 16_384),
                            format!("lsp:{server}:{operation}"),
                            false,
                            json!({"uri": uri, "line": line, "character": character}),
                        ))
                    }
                    "diagnostics" => {
                        // Sondear con una petición benigna para drenar notificaciones.
                        let _ = session.client.hover(&uri, 0, 0);
                        let items = session.client.diagnostics_for(&uri);
                        let rendered = if items.is_empty() {
                            "Sin diagnósticos publicados.".to_string()
                        } else {
                            serde_json::to_string_pretty(&items).unwrap_or_default()
                        };
                        Ok(tool_output(
                            truncate(&rendered, 32_768),
                            format!("lsp:{server}:diagnostics"),
                            false,
                            json!({"uri": uri, "count": items.len()}),
                        ))
                    }
                    other => Err(format!("operación LSP desconocida: {other}")),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nombres_seguros_y_limitados() {
        assert_eq!(
            external_tool_name("mcp", "Mi Server", "read file"),
            "mcp__mi_server__read_file"
        );
        assert_eq!(
            external_tool_name("lsp", "rust", "hover"),
            "lsp__rust__hover"
        );
        let long = external_tool_name("mcp", &"s".repeat(40), &"t".repeat(40));
        assert!(long.len() <= 64, "len={}", long.len());
        assert_eq!(
            long,
            external_tool_name("mcp", &"s".repeat(40), &"t".repeat(40))
        );
        assert!(long.starts_with("mcp__"));
        assert_eq!(sanitize_tool_component(""), "_");
        assert_eq!(sanitize_tool_component("Á/b.c"), "__b_c");
    }

    #[test]
    fn sin_configuracion_no_hay_herramientas() {
        let root = std::env::temp_dir().join(format!(
            "kitsune-v2-external-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let tools = ExternalTools::from_root(&root);
        assert!(tools.is_empty());
        assert!(tools.tools().is_empty());
        let mut backend: ExternalTools = tools;
        assert!(backend.call("mcp__x__y", &json!({})).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }
}
