//! Cliente MCP mínimo sobre stdio (H5): JSON-RPC 2.0 con una línea por mensaje.
//!
//! Lee la configuración de `.kitsune/mcp.json` (lista de servidores o
//! `{ "servers": [...] }`), lanza cada servidor con entorno saneado (sin claves
//! LLM) y permite `initialize`, `tools/list` y `tools/call`.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

fn default_enabled() -> bool {
    true
}

/// Servidor MCP declarado en `.kitsune/mcp.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerConfig {
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
}

/// Herramienta anunciada por un servidor MCP.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpTool {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub input_schema: Value,
}

/// Resultado del descubrimiento de un servidor.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpDiscovery {
    pub server: String,
    pub tools: Vec<McpTool>,
    pub error: Option<String>,
}

/// Ruta de la configuración MCP del proyecto.
pub fn mcp_config_path(root: &Path) -> PathBuf {
    root.join(".kitsune").join("mcp.json")
}

/// Interpreta el JSON de configuración MCP (array o `{ "servers": [...] }`).
pub fn parse_mcp_config(raw: &str) -> Result<Vec<McpServerConfig>, String> {
    let value: Value = serde_json::from_str(raw).map_err(|e| format!("mcp.json inválido: {e}"))?;
    let list = match value {
        Value::Array(items) => items,
        Value::Object(mut map) => map
            .remove("servers")
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default(),
        _ => return Err("mcp.json debe ser una lista o { \"servers\": [...] }".to_string()),
    };
    let mut servers = Vec::new();
    for item in list {
        let config: McpServerConfig =
            serde_json::from_value(item).map_err(|e| format!("servidor MCP inválido: {e}"))?;
        if !config.name.trim().is_empty() && !config.command.trim().is_empty() {
            servers.push(config);
        }
    }
    Ok(servers)
}

/// Carga los servidores MCP del proyecto (vacío si no hay archivo).
pub fn load_mcp_config(root: &Path) -> Vec<McpServerConfig> {
    std::fs::read_to_string(mcp_config_path(root))
        .ok()
        .and_then(|raw| parse_mcp_config(&raw).ok())
        .unwrap_or_default()
}

/// Entorno saneado para servidores MCP: allowlist y sin claves/tokens.
pub fn mcp_env(extra: &BTreeMap<String, String>) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = Vec::new();
    for key in [
        "PATH",
        "PATHEXT",
        "SYSTEMROOT",
        "COMSPEC",
        "TEMP",
        "TMP",
        "USERPROFILE",
        "HOME",
        "APPDATA",
        "LOCALAPPDATA",
        "WINDIR",
        "LANG",
        "LC_ALL",
    ] {
        if let Ok(value) = std::env::var(key) {
            env.push((key.to_string(), value));
        }
    }
    for (key, value) in extra {
        let upper = key.to_ascii_uppercase();
        if ["KEY", "TOKEN", "SECRET", "PASSWORD"]
            .iter()
            .any(|word| upper.contains(word))
        {
            continue;
        }
        env.retain(|(existing, _)| existing != key);
        env.push((key.clone(), value.clone()));
    }
    env
}

/// Transporte de líneas JSON-RPC (inyectable en tests).
pub trait JsonRpcTransport {
    fn send_line(&mut self, line: &str) -> Result<(), String>;
    fn recv_line(&mut self) -> Result<String, String>;
}

/// Transporte stdio sobre un proceso hijo.
pub struct StdioTransport {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl StdioTransport {
    pub fn spawn(config: &McpServerConfig, cwd: &Path) -> Result<Self, String> {
        let mut command = Command::new(&config.command);
        command
            .args(&config.args)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .env_clear();
        for (key, value) in mcp_env(&config.env) {
            command.env(key, value);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        let mut child = command
            .spawn()
            .map_err(|e| format!("no se pudo lanzar '{}': {e}", config.command))?;
        let stdin = child.stdin.take().ok_or("sin stdin")?;
        let stdout = child.stdout.take().ok_or("sin stdout")?;
        Ok(Self {
            child,
            stdin,
            stdout: BufReader::new(stdout),
        })
    }
}

impl Drop for StdioTransport {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl JsonRpcTransport for StdioTransport {
    fn send_line(&mut self, line: &str) -> Result<(), String> {
        writeln!(self.stdin, "{line}").map_err(|e| e.to_string())?;
        self.stdin.flush().map_err(|e| e.to_string())
    }

    fn recv_line(&mut self) -> Result<String, String> {
        let mut line = String::new();
        let read = self
            .stdout
            .read_line(&mut line)
            .map_err(|e| e.to_string())?;
        if read == 0 {
            return Err("el servidor MCP cerró la salida".to_string());
        }
        Ok(line)
    }
}

/// Cliente JSON-RPC para un servidor MCP.
pub struct McpClient<T: JsonRpcTransport> {
    transport: T,
    next_id: u64,
}

impl<T: JsonRpcTransport> McpClient<T> {
    pub fn new(transport: T) -> Self {
        Self {
            transport,
            next_id: 0,
        }
    }

    /// Envía una petición y espera la respuesta con el mismo `id`.
    pub fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.next_id += 1;
        let id = self.next_id;
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.transport.send_line(&message.to_string())?;
        loop {
            let line = self.transport.recv_line()?;
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let value: Value =
                serde_json::from_str(line).map_err(|e| format!("respuesta MCP no JSON: {e}"))?;
            if value.get("id").and_then(|v| v.as_u64()) != Some(id) {
                continue; // notificación o respuesta ajena
            }
            if let Some(error) = value.get("error") {
                let message = error
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("error MCP")
                    .to_string();
                return Err(format!("{method}: {message}"));
            }
            return Ok(value.get("result").cloned().unwrap_or(Value::Null));
        }
    }

    /// Envía una notificación (sin `id`) y no espera respuesta.
    pub fn notify(&mut self, method: &str, params: Value) -> Result<(), String> {
        let message = json!({"jsonrpc": "2.0", "method": method, "params": params});
        self.transport.send_line(&message.to_string())
    }

    /// Handshake MCP `initialize` + `notifications/initialized`.
    pub fn initialize(&mut self) -> Result<Value, String> {
        let result = self.request(
            "initialize",
            json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "kitsune", "version": crate::VERSION}
            }),
        )?;
        self.notify("notifications/initialized", json!({}))?;
        Ok(result)
    }

    /// Lista las herramientas del servidor.
    pub fn list_tools(&mut self) -> Result<Vec<McpTool>, String> {
        let result = self.request("tools/list", json!({}))?;
        let mut tools = Vec::new();
        if let Some(items) = result.get("tools").and_then(|v| v.as_array()) {
            for item in items {
                let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("");
                if name.is_empty() {
                    continue;
                }
                tools.push(McpTool {
                    name: name.to_string(),
                    description: item
                        .get("description")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    input_schema: item.get("inputSchema").cloned().unwrap_or(Value::Null),
                });
            }
        }
        Ok(tools)
    }

    /// Invoca una herramienta del servidor.
    pub fn call_tool(&mut self, name: &str, arguments: Value) -> Result<Value, String> {
        self.request("tools/call", json!({"name": name, "arguments": arguments}))
    }
}

/// Normaliza el `inputSchema` de una herramienta MCP a un esquema de objeto
/// válido para el tool-calling de OpenAI.
pub fn normalize_input_schema(schema: &Value) -> Value {
    let mut value = match schema {
        Value::Object(_) => schema.clone(),
        _ => json!({}),
    };
    if let Some(map) = value.as_object_mut() {
        map.entry("type").or_insert_with(|| json!("object"));
        if map.get("type").and_then(|v| v.as_str()) == Some("object") {
            map.entry("properties").or_insert_with(|| json!({}));
        }
    }
    value
}

/// Extrae texto legible y bandera de error del resultado de `tools/call`.
pub fn format_tool_result(result: &Value) -> (String, bool) {
    let is_error = result
        .get("isError")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if let Some(items) = result.get("content").and_then(|v| v.as_array()) {
        let mut parts = Vec::new();
        for item in items {
            match item.get("type").and_then(|v| v.as_str()) {
                Some("text") => {
                    if let Some(text) = item.get("text").and_then(|v| v.as_str()) {
                        parts.push(text.to_string());
                    }
                }
                Some("resource") => {
                    if let Some(text) = item.pointer("/resource/text").and_then(|v| v.as_str()) {
                        parts.push(text.to_string());
                    } else {
                        parts.push(item.to_string());
                    }
                }
                _ => parts.push(item.to_string()),
            }
        }
        if !parts.is_empty() {
            return (parts.join("\n"), is_error);
        }
    }
    if let Some(structured) = result.get("structuredContent") {
        return (
            serde_json::to_string_pretty(structured).unwrap_or_default(),
            is_error,
        );
    }
    (
        serde_json::to_string_pretty(result).unwrap_or_default(),
        is_error,
    )
}

/// Descubre herramientas de todos los servidores habilitados del proyecto.
pub fn discover_tools(root: &Path) -> Vec<McpDiscovery> {
    let mut discoveries = Vec::new();
    for config in load_mcp_config(root)
        .into_iter()
        .filter(|server| server.enabled)
    {
        let outcome = (|| -> Result<Vec<McpTool>, String> {
            let transport = StdioTransport::spawn(&config, root)?;
            let mut client = McpClient::new(transport);
            client.initialize()?;
            client.list_tools()
        })();
        let (tools, error) = match outcome {
            Ok(tools) => (tools, None),
            Err(error) => (Vec::new(), Some(error)),
        };
        discoveries.push(McpDiscovery {
            server: config.name,
            tools,
            error,
        });
    }
    discoveries
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    struct FakeTransport {
        sent: Vec<String>,
        incoming: VecDeque<String>,
    }

    impl JsonRpcTransport for FakeTransport {
        fn send_line(&mut self, line: &str) -> Result<(), String> {
            self.sent.push(line.to_string());
            Ok(())
        }
        fn recv_line(&mut self) -> Result<String, String> {
            self.incoming
                .pop_front()
                .ok_or_else(|| "sin más mensajes".to_string())
        }
    }

    #[test]
    fn parsea_configuracion_en_dos_formatos() {
        let servers = parse_mcp_config(
            r#"[{"name":"fs","command":"npx","args":["-y","server-fs"]},{"name":"x","command":"cmd","enabled":false}]"#,
        )
        .unwrap();
        assert_eq!(servers.len(), 2);
        assert!(servers[0].enabled);
        assert!(!servers[1].enabled);
        let wrapped =
            parse_mcp_config(r#"{"servers":[{"name":"db","command":"db-mcp"}]}"#).unwrap();
        assert_eq!(wrapped[0].name, "db");
        assert!(parse_mcp_config("no json").is_err());
    }

    #[test]
    fn entorno_mcp_no_filtra_claves() {
        let mut extra = BTreeMap::new();
        extra.insert("OPENAI_API_KEY".to_string(), "sk-secreto".to_string());
        extra.insert("MCP_TOKEN".to_string(), "tok".to_string());
        extra.insert("NIVEL".to_string(), "3".to_string());
        let env = mcp_env(&extra);
        assert!(env
            .iter()
            .all(|(key, _)| key != "OPENAI_API_KEY" && key != "MCP_TOKEN"));
        // La clave nunca debe llegar al proceso hijo: ni la variable ni su valor.
        assert!(env.iter().all(|(key, value)| key != "OPENAI_API_KEY"
            && value != "sk-secreto"
            && !value.contains("sk-secreto")
            && !key.contains("TOKEN")));
        assert!(env
            .iter()
            .any(|(key, value)| key == "NIVEL" && value == "3"));
    }

    #[test]
    fn cliente_empareja_id_ignora_notificaciones_y_lista_tools() {
        let incoming = VecDeque::from(vec![
            r#"{"jsonrpc":"2.0","method":"notifications/message","params":{}}"#.to_string(),
            r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2024-11-05"}}"#.to_string(),
            r#"{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"eco","description":"devuelve texto","inputSchema":{"type":"object"}}]}}"#.to_string(),
            r#"{"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"hola"}]}}"#.to_string(),
        ]);
        let transport = FakeTransport {
            sent: Vec::new(),
            incoming,
        };
        let mut client = McpClient::new(transport);
        let init = client.initialize().unwrap();
        assert_eq!(init["protocolVersion"], "2024-11-05");
        let tools = client.list_tools().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "eco");
        let result = client.call_tool("eco", json!({"texto": "hola"})).unwrap();
        assert_eq!(result["content"][0]["text"], "hola");
        assert!(client.transport.sent[1].contains("notifications/initialized"));
        assert!(client.transport.sent[2].contains("tools/list"));
    }

    #[test]
    fn esquema_normalizado_y_resultado_legible() {
        let schema = normalize_input_schema(&json!({"properties": {"x": {"type": "string"}}}));
        assert_eq!(schema["type"], "object");
        assert!(schema["properties"]["x"].is_object());
        let empty = normalize_input_schema(&Value::Null);
        assert_eq!(empty["type"], "object");
        assert!(empty["properties"].is_object());

        let (text, is_error) = format_tool_result(&json!({
            "content": [
                {"type": "text", "text": "hola"},
                {"type": "image", "data": "abc"}
            ]
        }));
        let (first, extra) = text.split_once('\n').unwrap_or(("", ""));
        assert_eq!(first, "hola");
        let parsed: Value = serde_json::from_str(extra).unwrap_or(Value::Null);
        assert_eq!(parsed["type"], "image");
        assert_eq!(parsed["data"], "abc");
        assert!(!is_error);
        let (structured, is_error) = format_tool_result(&json!({
            "isError": true,
            "structuredContent": {"motivo": "fallo"}
        }));
        assert!(is_error);
        assert!(structured.contains("fallo"));
    }

    #[test]
    fn propaga_errores_jsonrpc() {
        let incoming = VecDeque::from(vec![
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"método desconocido"}}"#
                .to_string(),
        ]);
        let mut client = McpClient::new(FakeTransport {
            sent: Vec::new(),
            incoming,
        });
        let error = client.request("raro/metodo", json!({})).unwrap_err();
        assert!(error.contains("método desconocido"));
    }
}
