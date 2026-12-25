//! Cliente LSP persistente mínimo (H5): framing `Content-Length`, JSON-RPC 2.0
//! y operaciones `initialize`, `didOpen`, `hover`, `definition` y diagnóstico.
//!
//! Configuración en `.kitsune/lsp.json` (lista o `{ "servers": [...] }`).

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

fn default_enabled() -> bool {
    true
}

/// Servidor LSP declarado en `.kitsune/lsp.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LspServerConfig {
    pub name: String,
    pub language: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: std::collections::BTreeMap<String, String>,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
}

/// Ruta de la configuración LSP del proyecto.
pub fn lsp_config_path(root: &Path) -> PathBuf {
    root.join(".kitsune").join("lsp.json")
}

/// Interpreta el JSON de configuración LSP.
pub fn parse_lsp_config(raw: &str) -> Result<Vec<LspServerConfig>, String> {
    let value: Value = serde_json::from_str(raw).map_err(|e| format!("lsp.json inválido: {e}"))?;
    let list = match value {
        Value::Array(items) => items,
        Value::Object(mut map) => map
            .remove("servers")
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default(),
        _ => return Err("lsp.json debe ser una lista o { \"servers\": [...] }".to_string()),
    };
    let mut servers = Vec::new();
    for item in list {
        let config: LspServerConfig =
            serde_json::from_value(item).map_err(|e| format!("servidor LSP inválido: {e}"))?;
        if !config.name.trim().is_empty() && !config.command.trim().is_empty() {
            servers.push(config);
        }
    }
    Ok(servers)
}

/// Carga los servidores LSP del proyecto.
pub fn load_lsp_config(root: &Path) -> Vec<LspServerConfig> {
    std::fs::read_to_string(lsp_config_path(root))
        .ok()
        .and_then(|raw| parse_lsp_config(&raw).ok())
        .unwrap_or_default()
}

/// Codifica un mensaje LSP con su cabecera `Content-Length`.
pub fn encode_message(value: &Value) -> String {
    let body = value.to_string();
    format!("Content-Length: {}\r\n\r\n{}", body.len(), body)
}

/// Lector de mensajes LSP con cabecera `Content-Length`.
pub struct FrameReader<R: BufRead> {
    reader: R,
}

impl<R: BufRead> FrameReader<R> {
    pub fn new(reader: R) -> Self {
        Self { reader }
    }

    pub fn read_message(&mut self) -> Result<Value, String> {
        let mut content_length: Option<usize> = None;
        loop {
            let mut line = String::new();
            let read = self
                .reader
                .read_line(&mut line)
                .map_err(|e| e.to_string())?;
            if read == 0 {
                return Err("el servidor LSP cerró la conexión".to_string());
            }
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                break;
            }
            if let Some(rest) = trimmed.strip_prefix("Content-Length:") {
                content_length = rest.trim().parse::<usize>().ok();
            }
        }
        let length = content_length.ok_or_else(|| "mensaje LSP sin Content-Length".to_string())?;
        if length > 32 * 1024 * 1024 {
            return Err("mensaje LSP demasiado grande".to_string());
        }
        let mut body = vec![0u8; length];
        self.reader
            .read_exact(&mut body)
            .map_err(|e| e.to_string())?;
        serde_json::from_slice(&body).map_err(|e| format!("JSON LSP inválido: {e}"))
    }
}

/// Transporte LSP (inyectable en tests).
pub trait LspTransport {
    fn send_raw(&mut self, bytes: &[u8]) -> Result<(), String>;
    fn read_message(&mut self) -> Result<Value, String>;
}

/// Transporte stdio sobre un proceso hijo.
pub struct StdioLspTransport {
    child: Child,
    stdin: ChildStdin,
    reader: FrameReader<BufReader<ChildStdout>>,
}

impl StdioLspTransport {
    pub fn spawn(config: &LspServerConfig, cwd: &Path) -> Result<Self, String> {
        let mut command = Command::new(&config.command);
        command
            .args(&config.args)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .env_clear();
        for (key, value) in crate::mcp::mcp_env(&config.env) {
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
            reader: FrameReader::new(BufReader::new(stdout)),
        })
    }
}

impl Drop for StdioLspTransport {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl LspTransport for StdioLspTransport {
    fn send_raw(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.stdin.write_all(bytes).map_err(|e| e.to_string())?;
        self.stdin.flush().map_err(|e| e.to_string())
    }

    fn read_message(&mut self) -> Result<Value, String> {
        self.reader.read_message()
    }
}

/// Convierte una ruta local en URI `file:///`.
pub fn path_to_uri(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    if text.starts_with('/') {
        format!("file://{text}")
    } else {
        format!("file:///{text}")
    }
}

/// Cliente LSP con diagnóstico asíncrono acumulado.
pub struct LspClient<T: LspTransport> {
    transport: T,
    next_id: u64,
    pub diagnostics: Vec<Value>,
    pub server_capabilities: Value,
}

impl<T: LspTransport> LspClient<T> {
    pub fn new(transport: T) -> Self {
        Self {
            transport,
            next_id: 0,
            diagnostics: Vec::new(),
            server_capabilities: Value::Null,
        }
    }

    /// Envía una petición y espera la respuesta con el mismo `id`.
    pub fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.next_id += 1;
        let id = self.next_id;
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.transport
            .send_raw(encode_message(&message).as_bytes())?;
        loop {
            let value = self.transport.read_message()?;
            if value.get("method").and_then(|v| v.as_str())
                == Some("textDocument/publishDiagnostics")
                && value.get("id").is_none()
            {
                self.diagnostics
                    .push(value.get("params").cloned().unwrap_or(Value::Null));
                continue;
            }
            if value.get("id").and_then(|v| v.as_u64()) != Some(id) {
                continue;
            }
            if let Some(error) = value.get("error") {
                let message = error
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("error LSP")
                    .to_string();
                return Err(format!("{method}: {message}"));
            }
            return Ok(value.get("result").cloned().unwrap_or(Value::Null));
        }
    }

    /// Envía una notificación LSP.
    pub fn notify(&mut self, method: &str, params: Value) -> Result<(), String> {
        let message = json!({"jsonrpc": "2.0", "method": method, "params": params});
        self.transport.send_raw(encode_message(&message).as_bytes())
    }

    /// Handshake `initialize` + `initialized`.
    pub fn initialize(&mut self, root: &Path) -> Result<Value, String> {
        let result = self.request(
            "initialize",
            json!({
                "processId": null,
                "rootUri": path_to_uri(root),
                "capabilities": {
                    "textDocument": {
                        "hover": {"contentFormat": ["markdown", "plaintext"]},
                        "definition": {"linkSupport": true},
                        "publishDiagnostics": {}
                    }
                }
            }),
        )?;
        self.server_capabilities = result.get("capabilities").cloned().unwrap_or(Value::Null);
        self.notify("initialized", json!({}))?;
        Ok(result)
    }

    /// Abre un documento en el servidor.
    pub fn did_open(&mut self, path: &Path, language_id: &str, text: &str) -> Result<(), String> {
        self.notify(
            "textDocument/didOpen",
            json!({
                "textDocument": {
                    "uri": path_to_uri(path),
                    "languageId": language_id,
                    "version": 1,
                    "text": text
                }
            }),
        )
    }

    /// Solicita hover en una posición 0-based.
    pub fn hover(&mut self, uri: &str, line: u32, character: u32) -> Result<Value, String> {
        self.request(
            "textDocument/hover",
            json!({"textDocument": {"uri": uri}, "position": {"line": line, "character": character}}),
        )
    }

    /// Solicita definición en una posición 0-based.
    pub fn definition(&mut self, uri: &str, line: u32, character: u32) -> Result<Value, String> {
        self.request(
            "textDocument/definition",
            json!({"textDocument": {"uri": uri}, "position": {"line": line, "character": character}}),
        )
    }

    /// Diagnósticos publicados para un `uri` concreto.
    pub fn diagnostics_for(&self, uri: &str) -> Vec<Value> {
        let mut out = Vec::new();
        for params in &self.diagnostics {
            if params.get("uri").and_then(|v| v.as_str()) == Some(uri) {
                if let Some(items) = params.get("diagnostics").and_then(|v| v.as_array()) {
                    out.extend(items.iter().cloned());
                }
            }
        }
        out
    }

    /// Cierra ordenadamente el servidor.
    pub fn shutdown(&mut self) -> Result<(), String> {
        let _ = self.request("shutdown", Value::Null)?;
        self.notify("exit", Value::Null)
    }
}

/// Resultado del descubrimiento de un servidor LSP.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LspDiscovery {
    pub server: String,
    pub language: String,
    pub capabilities: Option<Value>,
    pub error: Option<String>,
}

/// Arranca cada servidor LSP habilitado, hace `initialize` y lo cierra.
pub fn discover_servers(root: &Path) -> Vec<LspDiscovery> {
    let mut out = Vec::new();
    for config in load_lsp_config(root)
        .into_iter()
        .filter(|server| server.enabled)
    {
        let outcome = (|| -> Result<Value, String> {
            let transport = StdioLspTransport::spawn(&config, root)?;
            let mut client = LspClient::new(transport);
            let result = client.initialize(root)?;
            let _ = client.shutdown();
            Ok(result.get("capabilities").cloned().unwrap_or(Value::Null))
        })();
        let (capabilities, error) = match outcome {
            Ok(caps) => (Some(caps), None),
            Err(error) => (None, Some(error)),
        };
        out.push(LspDiscovery {
            server: config.name,
            language: config.language,
            capabilities,
            error,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::io::Cursor;

    struct FakeLsp {
        sent: Vec<String>,
        incoming: VecDeque<Value>,
    }

    impl LspTransport for FakeLsp {
        fn send_raw(&mut self, bytes: &[u8]) -> Result<(), String> {
            self.sent.push(String::from_utf8_lossy(bytes).to_string());
            Ok(())
        }
        fn read_message(&mut self) -> Result<Value, String> {
            self.incoming
                .pop_front()
                .ok_or_else(|| "sin más mensajes".to_string())
        }
    }

    #[test]
    fn framing_ida_y_vuelta() {
        let first =
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"ñ": "á"}});
        let second = json!({"jsonrpc": "2.0", "id": 2, "result": {"ok": true}});
        let bytes = format!("{}{}", encode_message(&first), encode_message(&second));
        let mut reader = FrameReader::new(Cursor::new(bytes.into_bytes()));
        assert_eq!(reader.read_message().unwrap(), first);
        assert_eq!(reader.read_message().unwrap(), second);
        assert!(reader.read_message().is_err());
        let encoded = encode_message(&first);
        assert!(encoded.starts_with(&format!(
            "Content-Length: {}\r\n\r\n",
            first.to_string().len()
        )));
    }

    #[test]
    fn uri_y_configuracion() {
        assert_eq!(
            path_to_uri(Path::new("C:\\repo\\a.rs")),
            "file:///C:/repo/a.rs"
        );
        let servers =
            parse_lsp_config(r#"[{"name":"rust","language":"rust","command":"rust-analyzer"}]"#)
                .unwrap();
        assert_eq!(servers[0].language, "rust");
        assert!(servers[0].enabled);
        assert!(parse_lsp_config("[]").unwrap().is_empty());
        assert!(parse_lsp_config("{").is_err());
    }

    #[test]
    fn cliente_initialize_hover_con_diagnosticos_intercalados() {
        let incoming = VecDeque::from(vec![
            json!({"jsonrpc": "2.0", "id": 1, "result": {"capabilities": {"hoverProvider": true}}}),
            json!({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": {"uri": "file:///a.rs", "diagnostics": []}}),
            json!({"jsonrpc": "2.0", "id": 2, "result": {"contents": {"kind": "markdown", "value": "fn main"}}}),
        ]);
        let transport = FakeLsp {
            sent: Vec::new(),
            incoming,
        };
        let mut client = LspClient::new(transport);
        let init = client.initialize(Path::new("C:\\repo")).unwrap();
        assert_eq!(init["capabilities"]["hoverProvider"], true);
        let hover = client.hover("file:///C:/repo/a.rs", 0, 3).unwrap();
        assert_eq!(hover["contents"]["value"], "fn main");
        assert_eq!(client.diagnostics.len(), 1);
        assert!(client.transport.sent[1].contains("initialized"));
        assert!(client.transport.sent[2].contains("textDocument/hover"));
    }
}
