//! Cliente MCP (Model Context Protocol) sobre stdio para Kitsune.
//!
//! Los servidores se declaran en `.kitsune/mcp.json` o en plugins declarativos
//! (`plugin.json` → `mcp`). Cada servidor habilitado se lanza como proceso hijo
//! con entorno saneado (allowlist + sin claves sensibles), se le hace el
//! handshake `initialize` (`protocolVersion 2024-11-05`) y se exponen sus
//! herramientas como `mcp__<servidor>__<tool>` con timeouts estrictos.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

fn default_true() -> bool {
    true
}

/// Servidor MCP declarado en `.kitsune/mcp.json` o en un plugin.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct McpServerConfig {
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

/// Herramienta anunciada por un servidor MCP.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct McpTool {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub input_schema: Value,
}

/// Herramienta MCP expuesta en el estado (UI / Ajustes → Extensiones).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct McpToolInfo {
    pub name: String,
    pub full_name: String,
    pub description: String,
}

/// Estado de un servidor MCP tras el último `refresh`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct McpServerStatus {
    pub name: String,
    pub command: String,
    pub enabled: bool,
    /// `"activo"` | `"inactivo"` | `"error"`.
    pub state: String,
    pub error: Option<String>,
    pub tools: Vec<McpToolInfo>,
    /// `"mcp.json"` o `"plugin:<name>"`.
    pub source: String,
}

/// Especificación de herramienta lista para el tool-calling del modelo.
#[derive(Clone, Debug, PartialEq)]
pub struct McpToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

/// Variables de entorno que se heredan del proceso padre.
const ENV_ALLOWLIST: [&str; 13] = [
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
];

/// Subcadenas (en mayúsculas) que descalifican una variable de `extra`.
const ENV_BLOCKED_WORDS: [&str; 7] = [
    "KEY",
    "TOKEN",
    "SECRET",
    "PASSWORD",
    "CREDENTIAL",
    "COOKIE",
    "AUTH",
];

const MAX_IGNORED_MESSAGES: usize = 200;
const MAX_STDERR_BYTES: usize = 2048;
const MAX_TOOLS_PER_SERVER: usize = 40;
const MAX_TOOL_DESCRIPTION_CHARS: usize = 150;
const MAX_ERROR_CHARS: usize = 240;
const MAX_TOOL_OUTPUT_CHARS: usize = 65_536;
const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(60);
const SHUTDOWN_GRACE: Duration = Duration::from_millis(400);
const CANCEL_POLL: Duration = Duration::from_millis(40);
const TOOL_NAME_MAX_LEN: usize = 64;

/// Ruta del archivo de configuración MCP del proyecto.
pub fn mcp_config_path(root: &Path) -> PathBuf {
    root.join(".kitsune").join("mcp.json")
}

/// Interpreta el JSON de configuración MCP (array raíz o `{ "servers": [...] }`).
/// Ignora entradas sin `name` o `command`.
pub fn parse_mcp_config(raw: &str) -> Result<Vec<McpServerConfig>, String> {
    let value: Value = serde_json::from_str(raw).map_err(|e| format!("mcp.json inválido: {e}"))?;
    let items: Vec<Value> = match value {
        Value::Array(items) => items,
        Value::Object(map) => match map.get("servers") {
            Some(Value::Array(items)) => items.clone(),
            Some(_) => return Err("mcp.json: 'servers' debe ser una lista".to_string()),
            None => Vec::new(),
        },
        _ => return Err("mcp.json debe ser una lista o { \"servers\": [...] }".to_string()),
    };
    let mut servers = Vec::new();
    for item in items {
        let mut config: McpServerConfig =
            serde_json::from_value(item).map_err(|e| format!("servidor MCP inválido: {e}"))?;
        config.name = config.name.trim().to_string();
        if config.name.is_empty() || config.command.trim().is_empty() {
            continue;
        }
        servers.push(config);
    }
    Ok(servers)
}

/// Clave normalizada para comparar variables de entorno (Windows es
/// case-insensitive; el resto de sistemas no).
fn env_key(key: &str) -> String {
    if cfg!(windows) {
        key.to_ascii_uppercase()
    } else {
        key.to_string()
    }
}

/// Entorno saneado para servidores MCP: allowlist del sistema + variables
/// `extra` descartando cualquier clave que parezca contener una credencial.
pub fn mcp_env(extra: &BTreeMap<String, String>) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for key in ENV_ALLOWLIST {
        if let Ok(value) = std::env::var(key) {
            seen.insert(env_key(key));
            env.push((key.to_string(), value));
        }
    }
    for (key, value) in extra {
        if key.trim().is_empty() {
            continue;
        }
        let upper = key.to_ascii_uppercase();
        if ENV_BLOCKED_WORDS.iter().any(|word| upper.contains(word)) {
            continue;
        }
        if !seen.insert(env_key(key)) {
            continue;
        }
        env.push((key.clone(), value.clone()));
    }
    env
}

/// Carga los servidores MCP del proyecto (`.kitsune/mcp.json`) y los declarados
/// por plugins habilitados. Si un nombre se repite, gana el primero.
/// Con `trust_project == false` no se lee ningún archivo del proyecto.
pub fn load_mcp_configs(
    workspace: &Path,
    disabled_plugins: &[String],
    trust_project: bool,
) -> Vec<(McpServerConfig, String)> {
    if !trust_project {
        return Vec::new();
    }
    let mut out: Vec<(McpServerConfig, String)> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    if let Ok(raw) = std::fs::read_to_string(mcp_config_path(workspace)) {
        match parse_mcp_config(&raw) {
            Ok(configs) => {
                for config in configs {
                    if seen.insert(config.name.clone()) {
                        out.push((config, "mcp.json".to_string()));
                    }
                }
            }
            Err(error) => {
                eprintln!("Aviso: .kitsune/mcp.json ignorado: {error}");
            }
        }
    }
    for (dir_name, mut manifest) in crate::plugins::load_manifests(workspace, disabled_plugins) {
        if manifest.name.trim().is_empty() {
            manifest.name = dir_name;
        }
        let plugin_name = manifest.name.clone();
        for config in manifest.mcp {
            if config.name.trim().is_empty() || config.command.trim().is_empty() {
                continue;
            }
            if seen.insert(config.name.clone()) {
                out.push((config, format!("plugin:{plugin_name}")));
            }
        }
    }
    out
}

/// Convierte texto libre en un componente de nombre de herramienta
/// (`[a-z0-9_-]`, resto `_`, vacío `_`).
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
    let hex = format!("{:x}", hasher.finalize());
    hex.chars().take(6).collect()
}

/// Nombre de herramienta `mcp__{server}__{tool}` con componentes saneados.
/// Si supera 64 caracteres se recorta y se añade `_<sha256[:6]>`.
pub fn external_tool_name(server: &str, tool: &str) -> String {
    let full = format!(
        "mcp__{}__{}",
        sanitize_tool_component(server),
        sanitize_tool_component(tool)
    );
    if full.len() <= TOOL_NAME_MAX_LEN {
        return full;
    }
    let hash = short_hash(&full);
    let keep = TOOL_NAME_MAX_LEN.saturating_sub(hash.len() + 1);
    let prefix: String = full.chars().take(keep).collect();
    format!("{prefix}_{hash}")
}

/// Garantiza un esquema de objeto válido para el tool-calling:
/// `{"type":"object","properties":{...}}`.
pub fn normalize_input_schema(schema: &Value) -> Value {
    let mut value = match schema {
        Value::Object(_) => schema.clone(),
        _ => json!({}),
    };
    if let Some(map) = value.as_object_mut() {
        if map.get("type").and_then(|v| v.as_str()) != Some("object") {
            map.insert("type".to_string(), json!("object"));
        }
        let properties_ok = map
            .get("properties")
            .map(|v| v.is_object())
            .unwrap_or(false);
        if !properties_ok {
            map.insert("properties".to_string(), json!({}));
        }
    }
    value
}

/// Extrae texto legible y bandera de error del resultado de `tools/call`.
pub fn format_tool_result(value: &Value) -> (String, bool) {
    let is_error = value
        .get("isError")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if let Some(items) = value.get("content").and_then(|v| v.as_array()) {
        let mut parts: Vec<String> = Vec::new();
        for item in items {
            if let Some(text) = item.get("text").and_then(|v| v.as_str()) {
                parts.push(text.to_string());
            } else if let Some(text) = item.pointer("/resource/text").and_then(|v| v.as_str()) {
                parts.push(text.to_string());
            } else {
                parts.push(item.to_string());
            }
        }
        if !parts.is_empty() {
            return (parts.join("\n"), is_error);
        }
    }
    if let Some(structured) = value.get("structuredContent") {
        let text = serde_json::to_string_pretty(structured).unwrap_or_default();
        return (text, is_error);
    }
    let text = serde_json::to_string_pretty(value).unwrap_or_default();
    (text, is_error)
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

fn truncate_error(message: &str) -> String {
    let collapsed = message.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= MAX_ERROR_CHARS {
        collapsed
    } else {
        let mut out: String = collapsed
            .chars()
            .take(MAX_ERROR_CHARS.saturating_sub(1))
            .collect();
        out.push('…');
        out
    }
}

fn truncate_output(text: String) -> String {
    if text.chars().count() <= MAX_TOOL_OUTPUT_CHARS {
        text
    } else {
        let mut short: String = text.chars().take(MAX_TOOL_OUTPUT_CHARS).collect();
        short.push('…');
        short
    }
}

fn describe_tool(server: &str, tool: &McpTool) -> String {
    let trimmed = truncate_chars(tool.description.trim(), MAX_TOOL_DESCRIPTION_CHARS);
    if trimmed.is_empty() {
        format!("Herramienta MCP '{}' del servidor '{server}'.", tool.name)
    } else {
        trimmed
    }
}

/// Sesión viva con un servidor MCP sobre stdio (una línea JSON-RPC por mensaje).
struct McpSession {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
    tools: Vec<McpTool>,
    config_name: String,
    stderr_tail: Arc<Mutex<Vec<u8>>>,
    killed: bool,
}

impl McpSession {
    async fn spawn(config: &McpServerConfig, workspace: &Path) -> Result<Self, String> {
        let mut command = Command::new(&config.command);
        command
            .args(&config.args)
            .current_dir(workspace)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env_clear()
            .kill_on_drop(true);
        for (key, value) in mcp_env(&config.env) {
            command.env(key, value);
        }
        #[cfg(windows)]
        {
            // CREATE_NO_WINDOW: evita abrir una consola visible en Windows.
            command.creation_flags(0x0800_0000);
        }
        let mut child = command
            .spawn()
            .map_err(|e| format!("no se pudo lanzar '{}': {e}", config.command))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "el proceso MCP no expone stdin".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "el proceso MCP no expone stdout".to_string())?;
        // Drenamos stderr en segundo plano y conservamos solo la cola (~2 KB)
        // para adjuntarla a los errores sin bloquear al proceso hijo.
        let stderr_tail: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        if let Some(mut stderr) = child.stderr.take() {
            let tail = Arc::clone(&stderr_tail);
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                loop {
                    match stderr.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if let Ok(mut guard) = tail.lock() {
                                guard.extend_from_slice(&buf[..n]);
                                let len = guard.len();
                                if len > MAX_STDERR_BYTES {
                                    guard.drain(0..len - MAX_STDERR_BYTES);
                                }
                            }
                        }
                    }
                }
            });
        }
        Ok(Self {
            child,
            stdin,
            stdout: BufReader::new(stdout),
            next_id: 0,
            tools: Vec::new(),
            config_name: config.name.clone(),
            stderr_tail,
            killed: false,
        })
    }

    fn stderr_suffix(&self) -> String {
        let text = self
            .stderr_tail
            .lock()
            .ok()
            .map(|guard| String::from_utf8_lossy(&guard).trim().to_string())
            .unwrap_or_default();
        if text.is_empty() {
            String::new()
        } else {
            format!(" (stderr: {text})")
        }
    }

    /// Mata el proceso sin bloquear (contextos síncronos/drop); intenta cosechar
    /// el hijo con `try_wait` para no dejar zombis.
    fn kill(&mut self) {
        self.killed = true;
        let _ = self.child.start_kill();
        let _ = self.child.try_wait();
    }

    /// Mata el proceso y espera brevemente a que termine (contextos async).
    async fn kill_and_reap(&mut self) {
        self.killed = true;
        let _ = self.child.start_kill();
        let _ = tokio::time::timeout(SHUTDOWN_GRACE, self.child.wait()).await;
    }

    fn is_dead(&mut self) -> bool {
        if self.killed {
            return true;
        }
        match self.child.try_wait() {
            Ok(Some(_)) => true,
            Ok(None) => false,
            Err(_) => true,
        }
    }

    async fn request(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        self.next_id = self.next_id.wrapping_add(1);
        let id = self.next_id;
        let message = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let mut payload = serde_json::to_string(&message).map_err(|e| {
            format!(
                "MCP {}: no se pudo serializar {method}: {e}",
                self.config_name
            )
        })?;
        payload.push('\n');
        let deadline = tokio::time::Instant::now() + timeout;
        let label = self.config_name.clone();
        let write_result = tokio::time::timeout_at(deadline, async {
            self.stdin.write_all(payload.as_bytes()).await?;
            self.stdin.flush().await
        })
        .await;
        match write_result {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                let suffix = self.stderr_suffix();
                self.kill_and_reap().await;
                return Err(format!(
                    "MCP {label}: no se pudo escribir {method}: {e}{suffix}"
                ));
            }
            Err(_) => {
                let suffix = self.stderr_suffix();
                self.kill_and_reap().await;
                return Err(format!(
                    "MCP {label}: {method}: tiempo de espera agotado al enviar{suffix}"
                ));
            }
        }

        let mut ignored = 0usize;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                let suffix = self.stderr_suffix();
                self.kill_and_reap().await;
                return Err(format!(
                    "MCP {label}: {method}: tiempo de espera agotado tras {} ms{}{}",
                    timeout.as_millis(),
                    if suffix.is_empty() { "" } else { " " },
                    suffix
                ));
            }
            let mut line = String::new();
            let read = tokio::time::timeout(remaining, self.stdout.read_line(&mut line)).await;
            let bytes = match read {
                Err(_) => {
                    let suffix = self.stderr_suffix();
                    self.kill_and_reap().await;
                    return Err(format!(
                        "MCP {label}: {method}: tiempo de espera agotado tras {} ms{}{}",
                        timeout.as_millis(),
                        if suffix.is_empty() { "" } else { " " },
                        suffix
                    ));
                }
                Ok(Err(e)) => {
                    let suffix = self.stderr_suffix();
                    self.kill_and_reap().await;
                    return Err(format!(
                        "MCP {label}: {method}: error leyendo respuesta: {e}{suffix}"
                    ));
                }
                Ok(Ok(bytes)) => bytes,
            };
            if bytes == 0 {
                let suffix = self.stderr_suffix();
                self.kill_and_reap().await;
                return Err(format!(
                    "MCP {label}: el servidor cerró la salida durante {method}{suffix}"
                ));
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                ignored += 1;
                if ignored > MAX_IGNORED_MESSAGES {
                    self.kill_and_reap().await;
                    return Err(format!(
                        "MCP {label}: {method}: demasiados mensajes ignorados"
                    ));
                }
                continue;
            }
            let value: Value = match serde_json::from_str(trimmed) {
                Ok(value) => value,
                Err(_) => {
                    ignored += 1;
                    if ignored > MAX_IGNORED_MESSAGES {
                        self.kill_and_reap().await;
                        return Err(format!(
                            "MCP {label}: {method}: demasiados mensajes no JSON"
                        ));
                    }
                    continue;
                }
            };
            let Some(obj) = value.as_object() else {
                ignored += 1;
                if ignored > MAX_IGNORED_MESSAGES {
                    self.kill_and_reap().await;
                    return Err(format!(
                        "MCP {label}: {method}: demasiados mensajes irrelevantes"
                    ));
                }
                continue;
            };
            // Ignorar peticiones/notificaciones servidor→cliente y respuestas
            // cuyo id no sea el numérico esperado.
            if obj.contains_key("method") || obj.get("id").and_then(|v| v.as_u64()) != Some(id) {
                ignored += 1;
                if ignored > MAX_IGNORED_MESSAGES {
                    self.kill_and_reap().await;
                    return Err(format!(
                        "MCP {label}: {method}: demasiados mensajes irrelevantes"
                    ));
                }
                continue;
            }
            let has_error = obj.get("error").map(|e| !e.is_null()).unwrap_or(false);
            let has_result = obj.contains_key("result");
            if !has_result && !has_error {
                ignored += 1;
                if ignored > MAX_IGNORED_MESSAGES {
                    self.kill_and_reap().await;
                    return Err(format!(
                        "MCP {label}: {method}: demasiados mensajes irrelevantes"
                    ));
                }
                continue;
            }
            if has_error && let Some(error) = obj.get("error") {
                let message = error
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("error MCP");
                return Err(format!("{method}: {message}"));
            }
            return Ok(obj.get("result").cloned().unwrap_or(Value::Null));
        }
    }

    async fn initialize(&mut self, timeout: Duration) -> Result<Value, String> {
        let result = self
            .request(
                "initialize",
                json!({
                    "protocolVersion": "2024-11-05",
                    "capabilities": {},
                    "clientInfo": {"name": "kitsune", "version": env!("CARGO_PKG_VERSION")}
                }),
                timeout,
            )
            .await?;
        let mut notification =
            json!({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}})
                .to_string();
        notification.push('\n');
        let label = self.config_name.clone();
        let write = async {
            self.stdin.write_all(notification.as_bytes()).await?;
            self.stdin.flush().await
        };
        let write_result = tokio::time::timeout(timeout, write).await;
        match write_result {
            Ok(Ok(())) => Ok(result),
            Ok(Err(e)) => {
                self.kill_and_reap().await;
                Err(format!(
                    "MCP {label}: no se pudo avisar notifications/initialized: {e}"
                ))
            }
            Err(_) => {
                self.kill_and_reap().await;
                Err(format!(
                    "MCP {label}: tiempo de espera agotado al avisar notifications/initialized"
                ))
            }
        }
    }

    async fn list_tools(&mut self, timeout: Duration) -> Result<Vec<McpTool>, String> {
        let result = self.request("tools/list", json!({}), timeout).await?;
        let mut tools: Vec<McpTool> = Vec::new();
        if let Some(items) = result.get("tools").and_then(|v| v.as_array()) {
            for item in items {
                if tools.len() >= MAX_TOOLS_PER_SERVER {
                    break;
                }
                let name = item
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();
                if name.is_empty() {
                    continue;
                }
                let description = truncate_chars(
                    item.get("description")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim(),
                    MAX_TOOL_DESCRIPTION_CHARS,
                );
                let input_schema = item.get("inputSchema").cloned().unwrap_or(Value::Null);
                tools.push(McpTool {
                    name: name.to_string(),
                    description,
                    input_schema,
                });
            }
        }
        self.tools = tools;
        Ok(self.tools.clone())
    }

    async fn call_tool(
        &mut self,
        name: &str,
        args: &Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        self.request(
            "tools/call",
            json!({"name": name, "arguments": args}),
            timeout,
        )
        .await
    }
}

async fn wait_cancel(cancel: &crate::agent::client::CancelFlag) {
    loop {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        tokio::time::sleep(CANCEL_POLL).await;
    }
}

/// Gestor de servidores MCP del workspace activo.
///
/// Mantiene las sesiones vivas, publica el estado de cada servidor para la UI
/// y enruta las llamadas `mcp__servidor__tool` hacia su proceso.
pub struct McpManager {
    /// Workspace del último `refresh` (se conserva para diagnósticos futuros).
    #[allow(dead_code)]
    workspace: PathBuf,
    sessions: BTreeMap<String, McpSession>,
    statuses: Vec<McpServerStatus>,
    routes: HashMap<String, (String, String)>,
    specs: Vec<McpToolSpec>,
    /// Estimación de tokens de `specs` cacheada (formato OpenAI / estándar).
    tokens_openai: usize,
    /// Estimación de tokens de `specs` cacheada (formato Anthropic).
    tokens_anthropic: usize,
    server_timeouts: BTreeMap<String, Option<u64>>,
}

impl Default for McpManager {
    fn default() -> Self {
        Self::new()
    }
}

impl McpManager {
    pub fn new() -> Self {
        Self {
            workspace: PathBuf::new(),
            sessions: BTreeMap::new(),
            statuses: Vec::new(),
            routes: HashMap::new(),
            specs: Vec::new(),
            tokens_openai: 0,
            tokens_anthropic: 0,
            server_timeouts: BTreeMap::new(),
        }
    }

    /// Cierra las sesiones actuales, recarga la configuración (`.kitsune/mcp.json`
    /// + plugins habilitados, solo si el workspace es confiable) y arranca los
    /// servidores habilitados. Los errores de un servidor no afectan al resto.
    pub async fn refresh(
        &mut self,
        workspace: &Path,
        disabled_servers: &[String],
        disabled_plugins: &[String],
        trust_project: bool,
    ) -> Vec<McpServerStatus> {
        for (_, mut session) in std::mem::take(&mut self.sessions) {
            session.kill_and_reap().await;
        }
        self.routes.clear();
        self.specs.clear();
        self.tokens_openai = 0;
        self.tokens_anthropic = 0;
        self.server_timeouts.clear();
        self.statuses.clear();
        self.workspace = workspace.to_path_buf();

        let configs = load_mcp_configs(workspace, disabled_plugins, trust_project);
        // Arrancamos todos los servidores habilitados en paralelo (mismo
        // timeout independiente por servidor) y luego confirmamos los
        // resultados en el orden original de la configuración para que el
        // orden de herramientas y la regla "primero gana" sean deterministas.
        let attempts = configs.into_iter().map(|(config, source)| async move {
            let disabled =
                !config.enabled || disabled_servers.iter().any(|name| name == &config.name);
            if disabled {
                return (config, source, None);
            }
            let handshake = config
                .timeout_ms
                .filter(|ms| *ms > 0)
                .map(Duration::from_millis)
                .unwrap_or(DEFAULT_HANDSHAKE_TIMEOUT);
            let attempt = tokio::time::timeout(handshake, async {
                let mut session = McpSession::spawn(&config, workspace).await?;
                session.initialize(handshake).await?;
                let tools = session.list_tools(handshake).await?;
                Ok::<(McpSession, Vec<McpTool>), String>((session, tools))
            })
            .await;
            let outcome = match attempt {
                Ok(inner) => inner,
                Err(_) => Err(format!(
                    "tiempo de espera agotado tras {} ms en el handshake MCP",
                    handshake.as_millis()
                )),
            };
            (config, source, Some(outcome))
        });
        let results = futures::future::join_all(attempts).await;

        for (config, source, result) in results {
            let Some(outcome) = result else {
                self.statuses.push(McpServerStatus {
                    name: config.name.clone(),
                    command: config.command.clone(),
                    enabled: false,
                    state: "inactivo".to_string(),
                    error: None,
                    tools: Vec::new(),
                    source,
                });
                continue;
            };
            match outcome {
                Ok((session, remote_tools)) => {
                    let mut tool_infos: Vec<McpToolInfo> = Vec::new();
                    for tool in remote_tools {
                        let full_name = external_tool_name(&config.name, &tool.name);
                        if self.routes.contains_key(&full_name) {
                            continue; // primero gana
                        }
                        let base = describe_tool(&config.name, &tool);
                        self.routes
                            .insert(full_name.clone(), (config.name.clone(), tool.name.clone()));
                        self.specs.push(McpToolSpec {
                            name: full_name.clone(),
                            description: format!("{base} (MCP {})", config.name),
                            parameters: normalize_input_schema(&tool.input_schema),
                        });
                        tool_infos.push(McpToolInfo {
                            name: tool.name.clone(),
                            full_name,
                            description: base,
                        });
                    }
                    self.server_timeouts
                        .insert(config.name.clone(), config.timeout_ms);
                    self.sessions.insert(config.name.clone(), session);
                    self.statuses.push(McpServerStatus {
                        name: config.name.clone(),
                        command: config.command.clone(),
                        enabled: true,
                        state: "activo".to_string(),
                        error: None,
                        tools: tool_infos,
                        source,
                    });
                }
                Err(error) => {
                    self.statuses.push(McpServerStatus {
                        name: config.name.clone(),
                        command: config.command.clone(),
                        enabled: true,
                        state: "error".to_string(),
                        error: Some(truncate_error(&error)),
                        tools: Vec::new(),
                        source,
                    });
                }
            }
        }
        self.recount_tokens();
        self.statuses.clone()
    }

    #[allow(dead_code)]
    pub fn statuses(&self) -> &[McpServerStatus] {
        &self.statuses
    }

    #[allow(dead_code)]
    pub fn statuses_cloned(&self) -> Vec<McpServerStatus> {
        self.statuses.clone()
    }

    pub fn tool_specs(&self) -> Vec<McpToolSpec> {
        self.specs.clone()
    }

    /// Estimación de tokens que ocupan las herramientas MCP en el prompt.
    /// Devuelve el valor cacheado (O(1)); se recalcula en `refresh` y
    /// `mark_error` mediante [`Self::recount_tokens`].
    pub fn tokens(&self, anthropic: bool) -> usize {
        if anthropic {
            self.tokens_anthropic
        } else {
            self.tokens_openai
        }
    }

    /// Recalcula las estimaciones de tokens de `specs` (una única
    /// serialización por herramienta para ambos formatos).
    fn recount_tokens(&mut self) {
        let mut openai = 0usize;
        let mut anthropic = 0usize;
        for spec in &self.specs {
            let payload = json!({
                "name": spec.name,
                "description": spec.description,
                "input_schema": spec.parameters,
            });
            let text = serde_json::to_string(&payload).unwrap_or_default();
            let base = crate::blood::compressor::estimate_tokens(&text);
            openai += base + 6;
            anthropic += base + 12;
        }
        self.tokens_openai = openai;
        self.tokens_anthropic = anthropic;
    }

    /// Invoca una herramienta MCP por su nombre completo `mcp__servidor__tool`.
    /// Respeta `cancel` (sondeado cada 40 ms) y el timeout configurado; si la
    /// sesión muere o se agota el tiempo, la mata y marca el servidor en error.
    pub async fn call(
        &mut self,
        full_name: &str,
        args: &Value,
        cancel: &crate::agent::client::CancelFlag,
    ) -> Result<(String, bool), String> {
        // Cancelación previa a la llamada: no mata la sesión ni marca error.
        if cancel.load(Ordering::Relaxed) {
            return Err("Cancelado por el usuario.".into());
        }
        let Some((server, remote)) = self.routes.get(full_name).cloned() else {
            return Err(format!("herramienta MCP desconocida: {full_name}"));
        };
        let inactive = format!("MCP {server} no está activo; pulsa Recargar MCP.");
        let dead = match self.sessions.get_mut(&server) {
            Some(session) => session.is_dead(),
            None => true,
        };
        if dead {
            self.mark_error(&server, &inactive);
            return Err(inactive);
        }
        let timeout = self
            .server_timeouts
            .get(&server)
            .and_then(|ms| *ms)
            .filter(|ms| *ms > 0)
            .map(Duration::from_millis)
            .unwrap_or(DEFAULT_CALL_TIMEOUT);
        let mut cancelled = false;
        let outcome = if let Some(session) = self.sessions.get_mut(&server) {
            let mut call = Box::pin(session.call_tool(&remote, args, timeout));
            let cancel_wait = wait_cancel(cancel);
            tokio::pin!(cancel_wait);
            let result = tokio::select! {
                biased;
                _ = &mut cancel_wait => {
                    cancelled = true;
                    Err(format!("MCP {server}: llamada cancelada ({full_name})"))
                }
                result = &mut call => result,
            };
            drop(call);
            if cancelled {
                session.kill_and_reap().await;
            }
            result
        } else {
            Err(inactive.clone())
        };
        match outcome {
            Ok(value) => {
                let (text, is_error) = format_tool_result(&value);
                Ok((truncate_output(text), is_error))
            }
            Err(error) => {
                let dead_now = self
                    .sessions
                    .get_mut(&server)
                    .map(|session| session.is_dead())
                    .unwrap_or(true);
                if dead_now || cancelled {
                    self.mark_error(&server, &error);
                }
                Err(error)
            }
        }
    }

    /// Marca un servidor en estado de error, retira sus herramientas de
    /// `routes`/`specs` (el modelo deja de ofrecerlas hasta Recargar MCP) y
    /// mata su proceso si sigue vivo.
    fn mark_error(&mut self, server: &str, message: &str) {
        if let Some(status) = self
            .statuses
            .iter_mut()
            .find(|status| status.name == server)
        {
            status.state = "error".to_string();
            status.error = Some(truncate_error(message));
            status.tools.clear();
        }
        let removed: Vec<String> = self
            .routes
            .iter()
            .filter(|(_, (owner, _))| owner == server)
            .map(|(name, _)| name.clone())
            .collect();
        self.routes.retain(|_, (owner, _)| owner != server);
        self.specs
            .retain(|spec| !removed.iter().any(|name| name == &spec.name));
        self.recount_tokens();
        if let Some(session) = self.sessions.get_mut(server) {
            session.kill();
        }
    }

    /// Envía `start_kill` a todas las sesiones (también se invoca en `Drop`).
    pub fn close_all(&mut self) {
        for session in self.sessions.values_mut() {
            session.kill();
        }
    }
}

impl Drop for McpManager {
    fn drop(&mut self) {
        self.close_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kitsune-mcp-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parsea_config_en_array_y_objeto() {
        let servers = parse_mcp_config(
            r#"[
                {"name":"fs","command":"npx","args":["-y","server-fs"],"env":{"NIVEL":"3"}},
                {"name":"x","command":"cmd","enabled":false,"timeout_ms":1500},
                {"name":"","command":"ignorado"},
                {"name":"sin-cmd","command":"  "}
            ]"#,
        )
        .unwrap();
        assert_eq!(servers.len(), 2);
        assert_eq!(servers[0].name, "fs");
        assert!(servers[0].enabled);
        assert_eq!(servers[0].env.get("NIVEL").map(String::as_str), Some("3"));
        assert_eq!(servers[0].timeout_ms, None);
        assert!(!servers[1].enabled);
        assert_eq!(servers[1].timeout_ms, Some(1500));

        let wrapped =
            parse_mcp_config(r#"{"servers":[{"name":"db","command":"db-mcp"}]}"#).unwrap();
        assert_eq!(wrapped.len(), 1);
        assert_eq!(wrapped[0].name, "db");
        assert!(wrapped[0].enabled);
        assert!(wrapped[0].timeout_ms.is_none());
    }

    #[test]
    fn parsea_config_rechaza_json_y_clases_invalidas() {
        assert!(parse_mcp_config("no json").is_err());
        assert!(parse_mcp_config("42").is_err());
        assert!(parse_mcp_config(r#""texto""#).is_err());
        assert!(parse_mcp_config(r#"{"servers":"no"}"#).is_err());
        assert!(parse_mcp_config(r#"[{"command":"sin-nombre"}]"#).is_err());
        assert!(parse_mcp_config("[]").unwrap().is_empty());
        assert!(parse_mcp_config(r#"{"servers":[]}"#).unwrap().is_empty());
        assert!(parse_mcp_config("{}").unwrap().is_empty());
    }

    #[test]
    fn entorno_mcp_filtra_claves_sensibles() {
        let mut extra = BTreeMap::new();
        extra.insert("OPENAI_API_KEY".to_string(), "sk-secreto".to_string());
        extra.insert("openai_api_key".to_string(), "sk-secreto-2".to_string());
        extra.insert("MCP_TOKEN".to_string(), "tok".to_string());
        extra.insert("MyToken".to_string(), "tok2".to_string());
        extra.insert("db_password".to_string(), "pw".to_string());
        extra.insert("CLIENT_SECRET".to_string(), "sec".to_string());
        extra.insert("MY_CREDENTIAL".to_string(), "cred".to_string());
        extra.insert("SESSION_COOKIE".to_string(), "cookie".to_string());
        extra.insert("SERVICE_AUTH".to_string(), "auth".to_string());
        extra.insert("nivel".to_string(), "3".to_string());
        extra.insert("RUTA_DATOS".to_string(), "/datos".to_string());
        extra.insert("  ".to_string(), "vacía".to_string());
        let env = mcp_env(&extra);

        for (key, value) in &env {
            assert!(
                value != "sk-secreto" && value != "sk-secreto-2",
                "filtración de clave en {key}"
            );
            assert!(
                value != "pw"
                    && value != "tok"
                    && value != "tok2"
                    && value != "sec"
                    && value != "cred"
                    && value != "cookie"
                    && value != "auth",
                "filtración de credencial en {key}"
            );
            let upper = key.to_ascii_uppercase();
            assert!(
                !ENV_BLOCKED_WORDS.iter().any(|word| upper.contains(word)),
                "clave sensible filtrada: {key}"
            );
        }
        assert!(
            env.iter()
                .any(|(key, value)| key == "nivel" && value == "3")
        );
        assert!(
            env.iter()
                .any(|(key, value)| key == "RUTA_DATOS" && value == "/datos")
        );
        // No se duplican claves de la allowlist (case-insensitive en Windows).
        let path_count = env
            .iter()
            .filter(|(key, _)| key.eq_ignore_ascii_case("PATH"))
            .count();
        assert!(path_count <= 1, "PATH duplicado: {path_count}");
    }

    #[test]
    fn nombre_externo_sanea_y_recorta_a_64() {
        assert_eq!(sanitize_tool_component("Eco Server/1"), "eco_server_1");
        assert_eq!(sanitize_tool_component("ABC_def-9"), "abc_def-9");
        assert_eq!(sanitize_tool_component(""), "_");
        assert_eq!(sanitize_tool_component("!!!"), "___");

        let short = external_tool_name("Docs", "Buscar Archivos");
        assert_eq!(short, "mcp__docs__buscar_archivos");
        assert!(short.len() <= 64);

        let long_server = "servidor-con-un-nombre-realmente-largo-para-mcp";
        let long_tool = "herramienta_con_un_nombre_igualmente_extremadamente_largo";
        let full = external_tool_name(long_server, long_tool);
        assert!(full.len() <= 64, "len = {}", full.len());
        assert!(full.starts_with("mcp__servidor-con"));
        let expected_hash = short_hash(&format!(
            "mcp__{}__{}",
            sanitize_tool_component(long_server),
            sanitize_tool_component(long_tool)
        ));
        assert!(full.ends_with(&format!("_{expected_hash}")));
        assert_eq!(expected_hash.len(), 6);
        assert_eq!(full, external_tool_name(long_server, long_tool));
        assert_ne!(full, external_tool_name(long_server, "otra"));
    }

    #[test]
    fn normaliza_esquema_de_entrada() {
        let schema = normalize_input_schema(&json!({"properties": {"x": {"type": "string"}}}));
        assert_eq!(schema["type"], "object");
        assert!(schema["properties"]["x"].is_object());

        let empty = normalize_input_schema(&Value::Null);
        assert_eq!(empty["type"], "object");
        assert!(empty["properties"].is_object());

        let raro = normalize_input_schema(&json!({"type": "string", "properties": 5}));
        assert_eq!(raro["type"], "object");
        assert!(raro["properties"].is_object());
    }

    #[test]
    fn formatea_resultado_de_herramienta() {
        let (text, is_error) = format_tool_result(&json!({
            "content": [
                {"type": "text", "text": "hola"},
                {"type": "text", "text": "mundo"},
                {"type": "resource", "resource": {"uri": "file:///a", "text": "recurso"}}
            ]
        }));
        assert_eq!(text, "hola\nmundo\nrecurso");
        assert!(!is_error);

        let (text, is_error) = format_tool_result(&json!({
            "content": [
                {"type": "text", "text": "uno"},
                {"type": "image", "data": "abc"}
            ]
        }));
        let (first, extra) = text.split_once('\n').unwrap_or(("", ""));
        assert_eq!(first, "uno");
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

        let (fallback, is_error) = format_tool_result(&json!({"resultado": 7}));
        assert!(!is_error);
        assert!(fallback.contains("resultado"));

        // Un content vacío cae al fallback structuredContent / JSON.
        let (structured_empty, _) = format_tool_result(&json!({
            "content": [],
            "structuredContent": {"ok": true}
        }));
        assert!(structured_empty.contains("ok"));
    }

    #[test]
    fn truncate_error_no_desborda_con_limites_pequenos() {
        assert_eq!(truncate_error("  hola   mundo  "), "hola mundo");
        let long = "x".repeat(MAX_ERROR_CHARS * 2);
        let cut = truncate_error(&long);
        assert_eq!(cut.chars().count(), MAX_ERROR_CHARS);
        assert!(cut.ends_with('…'));
        assert_eq!(truncate_error(""), "");
    }

    #[test]
    fn mark_error_retira_rutas_y_specs_del_servidor() {
        let mut manager = McpManager::new();
        manager.statuses.push(McpServerStatus {
            name: "docs".to_string(),
            command: "docs-mcp".to_string(),
            enabled: true,
            state: "activo".to_string(),
            error: None,
            tools: vec![McpToolInfo {
                name: "buscar".to_string(),
                full_name: "mcp__docs__buscar".to_string(),
                description: "Busca".to_string(),
            }],
            source: "mcp.json".to_string(),
        });
        manager.statuses.push(McpServerStatus {
            name: "otro".to_string(),
            command: "otro-mcp".to_string(),
            enabled: true,
            state: "activo".to_string(),
            error: None,
            tools: Vec::new(),
            source: "mcp.json".to_string(),
        });
        for (server, tool) in [("docs", "buscar"), ("otro", "listar")] {
            manager.routes.insert(
                format!("mcp__{server}__{tool}"),
                (server.to_string(), tool.to_string()),
            );
            manager.specs.push(McpToolSpec {
                name: format!("mcp__{server}__{tool}"),
                description: format!("{tool} ({server})"),
                parameters: json!({"type": "object", "properties": {}}),
            });
        }

        manager.mark_error("docs", "proceso terminado");

        let status = manager
            .statuses
            .iter()
            .find(|s| s.name == "docs")
            .expect("status docs");
        assert_eq!(status.state, "error");
        assert_eq!(status.error.as_deref(), Some("proceso terminado"));
        assert!(status.tools.is_empty());
        assert!(!manager.routes.contains_key("mcp__docs__buscar"));
        assert!(manager.routes.contains_key("mcp__otro__listar"));
        assert!(
            !manager
                .tool_specs()
                .iter()
                .any(|s| s.name == "mcp__docs__buscar")
        );
        assert!(
            manager
                .tool_specs()
                .iter()
                .any(|s| s.name == "mcp__otro__listar")
        );
    }

    #[tokio::test]
    async fn call_cancelada_antes_de_empezar_no_marca_error() {
        let mut manager = McpManager::new();
        manager.statuses.push(McpServerStatus {
            name: "docs".to_string(),
            command: "docs-mcp".to_string(),
            enabled: true,
            state: "activo".to_string(),
            error: None,
            tools: Vec::new(),
            source: "mcp.json".to_string(),
        });
        manager.routes.insert(
            "mcp__docs__buscar".to_string(),
            ("docs".to_string(), "buscar".to_string()),
        );
        let cancel: crate::agent::client::CancelFlag =
            Arc::new(std::sync::atomic::AtomicBool::new(true));
        let result = manager.call("mcp__docs__buscar", &json!({}), &cancel).await;
        assert_eq!(result, Err("Cancelado por el usuario.".to_string()));
        assert_eq!(manager.statuses()[0].state, "activo");
        assert!(manager.routes.contains_key("mcp__docs__buscar"));
    }

    #[test]
    fn tokens_cero_sin_specs_y_estimacion_con_specs() {
        let mut manager = McpManager::new();
        assert!(manager.statuses().is_empty());
        assert!(manager.tool_specs().is_empty());
        assert_eq!(manager.tokens(false), 0);
        assert_eq!(manager.tokens(true), 0);
        assert_eq!(manager.statuses_cloned(), Vec::new());

        manager.specs.push(McpToolSpec {
            name: "mcp__docs__buscar".to_string(),
            description: "Busca documentación (MCP docs)".to_string(),
            parameters: normalize_input_schema(&json!({
                "properties": {"q": {"type": "string"}}
            })),
        });
        manager.recount_tokens();
        let standard = manager.tokens(false);
        let anthropic = manager.tokens(true);
        assert!(standard > 0);
        assert!(
            anthropic > standard,
            "Anthropic añade más overhead por tool"
        );
        assert_eq!(manager.tool_specs().len(), 1);
        assert_eq!(manager.tool_specs()[0].name, "mcp__docs__buscar");
    }

    #[test]
    fn carga_configs_de_mcp_json_y_plugins_sin_duplicar() {
        let workspace = temp_dir("ws");
        std::fs::create_dir_all(workspace.join(".kitsune")).unwrap();
        std::fs::write(
            mcp_config_path(&workspace),
            r#"[
                {"name":"fs","command":"npx","args":["-y","server-fs"]},
                {"name":"docs","command":"mcp-json-docs"}
            ]"#,
        )
        .unwrap();
        let plugin_dir = workspace.join(".kitsune").join("plugins").join("equipo");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        std::fs::write(
            plugin_dir.join("plugin.json"),
            r#"{
                "name": "revision-equipo",
                "version": "0.1.0",
                "mcp": [
                    {"name":"docs","command":"plugin-docs"},
                    {"name":"git","command":"plugin-git","enabled":false},
                    {"name":"","command":"ignorado"}
                ]
            }"#,
        )
        .unwrap();

        let configs = load_mcp_configs(&workspace, &[], true);
        let names: Vec<(&str, &str)> = configs
            .iter()
            .map(|(config, source)| (config.name.as_str(), source.as_str()))
            .collect();
        assert_eq!(
            names,
            vec![
                ("fs", "mcp.json"),
                ("docs", "mcp.json"),
                ("git", "plugin:revision-equipo"),
            ]
        );
        // El primero gana: "docs" apunta al comando de mcp.json, no al del plugin.
        assert_eq!(configs[1].0.command, "mcp-json-docs");
        assert!(!configs[2].0.enabled);

        // Con el plugin deshabilitado solo quedan los de mcp.json.
        let sin_plugin = load_mcp_configs(&workspace, &["revision-equipo".to_string()], true);
        assert_eq!(sin_plugin.len(), 2);
        assert!(sin_plugin.iter().all(|(_, source)| source == "mcp.json"));

        // Workspace no confiable: se ignoran mcp.json y los servidores de plugins.
        assert!(load_mcp_configs(&workspace, &[], false).is_empty());
        assert!(load_mcp_configs(&workspace, &["revision-equipo".to_string()], false).is_empty());

        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[tokio::test]
    async fn refresh_sin_confianza_no_carga_mcp_del_proyecto() {
        let workspace = temp_dir("ws-untrusted");
        std::fs::create_dir_all(workspace.join(".kitsune")).unwrap();
        std::fs::write(
            mcp_config_path(&workspace),
            r#"[{"name":"fs","command":"binario-mcp-inexistente","enabled":true}]"#,
        )
        .unwrap();
        let mut manager = McpManager::new();

        // Sin confianza no se lanza ningún proceso ni se publican servidores.
        let statuses = manager.refresh(&workspace, &[], &[], false).await;
        assert!(statuses.is_empty());
        assert!(manager.statuses().is_empty());
        assert!(manager.tool_specs().is_empty());

        let _ = std::fs::remove_dir_all(&workspace);
    }
}
