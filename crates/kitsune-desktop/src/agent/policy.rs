//! Política determinista de permisos: hard-denies inmutables, reglas de sesión/proyecto,
//! defaults por modo (Ask vs Auto-Approve) y allowlist de shell seguro.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::{Regex, RegexBuilder};
use serde_json::Value;

use crate::agent::events::{AgentMode, ApprovalDecision, AutonomyMode, RiskLevel};
use crate::blood::registry::{self, ToolCategory};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect {
    Allow,
    Ask,
    Deny,
}

#[derive(Clone, Debug)]
pub struct PolicyDecision {
    pub effect: Effect,
    pub reason: String,
    pub risk: RiskLevel,
}

impl PolicyDecision {
    fn allow(reason: impl Into<String>) -> Self {
        Self {
            effect: Effect::Allow,
            reason: reason.into(),
            risk: RiskLevel::Low,
        }
    }

    fn ask(reason: impl Into<String>, risk: RiskLevel) -> Self {
        Self {
            effect: Effect::Ask,
            reason: reason.into(),
            risk,
        }
    }

    fn deny(reason: impl Into<String>) -> Self {
        Self {
            effect: Effect::Deny,
            reason: reason.into(),
            risk: RiskLevel::High,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Policy {
    pub mode: AutonomyMode,
    pub agent_mode: AgentMode,
    allow_session: BTreeSet<String>,
    allow_project: BTreeSet<String>,
    project_file: PathBuf,
}

/// Herramientas permitidas en Modo PLAN (solo lectura/análisis).
pub fn plan_allowed_tool(tool: &str) -> bool {
    matches!(
        tool,
        "blood_map"
            | "blood_grep"
            | "blood_find"
            | "blood_json"
            | "read_file"
            | "spawn_subagent"
            | "question"
            | "skill"
            | "propose_learning"
            | "web_search"
            | "web_fetch"
            | "process_list"
    )
}

static SHELL_HARD_DENY: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    let patterns = [
        r"(?i)\brm\s+(-[a-z]*r[a-z]*f|-[a-z]*f[a-z]*r)[a-z]*\s+(/|~|\$home|\.\.?)(\s|/|\*|$)",
        r"(?i)\bremove-item\b[^\n]*(-recurse|-r)\b[^\n]*(-force|-fo)\b[^\n]*\s(c:\\(\s|$|\*)|/|~|\$home)",
        r"(?i)(^|[;&|]\s*)\s*(format|diskpart|bcdedit|shutdown|restart-computer|stop-computer)\b",
        r"(?i)\b(iex|invoke-expression)\b",
        r"(?i)\bgit\s+push\b[^\n]*--force",
        r"(?i)\bgit\s+clean\b[^\n]*(-[a-z]*f[a-z]*x|-[a-z]*x[a-z]*f)",
        r"(?i)\breg\s+delete\b",
        r"(?i)\b(mkfs|dd)\b[^\n]*\bof=/dev/",
        r"(?i)\b(curl|wget)\b[^\n]*\|\s*(sh|bash|zsh|iex|powershell|pwsh)\b",
        r"(?i)\brm\s+(-[a-z]*r[a-z]*f)[a-z]*\s+\.\s*$",
        r"(?i)\bgit\s+clean\b[^\n]*(-[a-z]*f|--force)",
    ];
    patterns
        .iter()
        .filter_map(|p| RegexBuilder::new(p).case_insensitive(true).build().ok())
        .collect()
});

pub fn is_sensitive_path(raw: &str) -> bool {
    let normalized = raw.replace('\\', "/").to_ascii_lowercase();
    let segments: Vec<&str> = normalized
        .split('/')
        .filter(|segment| !segment.is_empty() && *segment != ".")
        .collect();
    let Some(name) = segments.last().copied() else {
        return false;
    };
    if name == ".env.example"
        || name == ".env.sample"
        || name == ".env.template"
        || name.ends_with(".env.sample")
        || name.ends_with(".env.template")
    {
        return false;
    }
    name == ".env"
        || name.starts_with(".env.")
        || name.ends_with(".pem")
        || name.ends_with(".key")
        || name.ends_with(".p12")
        || name.ends_with(".pfx")
        || name == "id_rsa"
        || name == "id_ed25519"
        || name == "id_ecdsa"
        || name == "id_dsa"
        || name == ".netrc"
        || name == ".npmrc"
        || name == ".pypirc"
        || name.contains("credentials")
        || matches!(
            name,
            "preferences.json" | "sessions.json" | "kitsune.db" | "models_cache.json"
        )
        || segments.iter().any(|segment| {
            matches!(
                *segment,
                ".ssh" | ".gnupg" | "secrets" | "artifacts" | "proposals"
            )
        })
}

fn path_has_parent_segment(raw: &str) -> bool {
    raw.split(['/', '\\']).any(|segment| segment == "..")
}

/// ¿Ruta de un archivo Markdown (`.md`) de plan? No distingue mayúsculas y
/// rechaza rutas vacías, con `..` o meramente `.md`.
fn is_plan_markdown_path(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || path_has_parent_segment(trimmed) {
        return false;
    }
    let normalized = trimmed.replace('\\', "/").to_ascii_lowercase();
    let name = normalized.rsplit('/').next().unwrap_or("");
    name.ends_with(".md") && name.len() > 3
}

fn stable_hash_hex(text: &str) -> String {
    // FNV-1a de 64 bits: estable entre ejecuciones para claves de permisos.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.as_bytes() {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

fn is_protected_write_path(raw: &str) -> Option<&'static str> {
    let normalized = raw.replace('\\', "/").to_ascii_lowercase();
    let trimmed = normalized.trim_start_matches("./");
    let segments: Vec<&str> = trimmed.split('/').filter(|s| !s.is_empty()).collect();
    if segments.contains(&".git") {
        return Some("escritura en .git protegida");
    }
    if segments.contains(&".kitsune") {
        return Some("escritura en .kitsune protegida");
    }
    if normalized.contains("permissions-audit") {
        return Some("archivo de auditoría protegido");
    }
    None
}

fn is_dangerous_delete_target(token: &str) -> bool {
    let raw = token
        .trim_matches(|c| matches!(c, '"' | '\'' | '`'))
        .to_ascii_lowercase();
    if raw.is_empty() {
        return false;
    }
    if matches!(raw.as_str(), "/" | "/*" | "*" | ".*") {
        return true;
    }
    let stripped = raw.trim_end_matches(['/', '\\']);
    if matches!(
        stripped,
        "~" | "$home" | "${home}" | "$env:userprofile" | "$env:home" | "%userprofile%" | "." | ".."
    ) {
        return true;
    }
    let bytes = raw.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
    {
        let rest = raw[3..].trim_matches('*').trim_end_matches(['/', '\\']);
        return rest.is_empty() || rest == "." || rest == "..";
    }
    false
}

fn dangerous_delete_command(command: &str) -> Option<String> {
    for segment in command.split([';', '|', '&', '\n', '\r']) {
        let tokens: Vec<&str> = segment.split_whitespace().collect();
        let Some(program) = tokens.first() else {
            continue;
        };
        let program = program
            .trim_matches(|c| matches!(c, '"' | '\'' | '`'))
            .to_ascii_lowercase();
        match program.as_str() {
            "rm" => {
                let mut recursive = false;
                let mut force = false;
                let mut targets: Vec<&str> = Vec::new();
                for token in &tokens[1..] {
                    let token = token.trim_matches(|c| matches!(c, '"' | '\'' | '`'));
                    if token.is_empty() || token == "--" {
                        continue;
                    }
                    if token.starts_with("--") {
                        recursive |= token == "--recursive";
                        force |= token == "--force";
                    } else if token.starts_with('-') && token.len() > 1 {
                        recursive |= token.chars().any(|c| c == 'r' || c == 'R');
                        force |= token.chars().any(|c| c == 'f' || c == 'F');
                    } else {
                        targets.push(token);
                    }
                }
                if recursive
                    && force
                    && targets
                        .iter()
                        .any(|target| is_dangerous_delete_target(target))
                {
                    return Some(
                        "comando bloqueado por seguridad (rm recursivo/forzado sobre ruta crítica)"
                            .to_string(),
                    );
                }
            }
            "remove-item" | "ri" => {
                let mut recursive = false;
                let mut force = false;
                let mut targets: Vec<&str> = Vec::new();
                for token in &tokens[1..] {
                    let token = token.trim_matches(|c| matches!(c, '"' | '\'' | '`'));
                    if token.is_empty() {
                        continue;
                    }
                    let lower = token.to_ascii_lowercase();
                    if lower == "-recurse" || lower == "-r" || lower.starts_with("-recurse") {
                        recursive = true;
                    } else if lower == "-force" || lower == "-fo" {
                        force = true;
                    } else if lower.starts_with('-') {
                        continue;
                    } else {
                        targets.push(token);
                    }
                }
                if recursive
                    && force
                    && targets
                        .iter()
                        .any(|target| is_dangerous_delete_target(target))
                {
                    return Some(
                        "comando bloqueado por seguridad (Remove-Item recursivo/forzado sobre ruta crítica)"
                            .to_string(),
                    );
                }
            }
            _ => {}
        }
    }
    None
}

pub fn hard_deny_shell(command: &str) -> Option<String> {
    for re in SHELL_HARD_DENY.iter() {
        if let Some(m) = re.find(command) {
            return Some(format!(
                "comando bloqueado por seguridad (patrón destructivo: '{}')",
                m.as_str().trim()
            ));
        }
    }
    dangerous_delete_command(command)
}

fn has_shell_metachars(command: &str) -> bool {
    [
        ";", "&", "|", ">", "<", "$(", "`", "\n", "\r", "(", ")", "{", "}", "$", "@", "!", "\0",
    ]
    .iter()
    .any(|token| command.contains(token))
}

/// Argumentos que convierten un comando de apariencia inocua en ejecución
/// arbitraria o escritura/lectura peligrosa (no se auto-aprueban).
fn tool_args_risky(program: &str, rest: &[&str]) -> Option<String> {
    let lower: Vec<String> = rest.iter().map(|s| s.to_ascii_lowercase()).collect();
    let has_flag = |prefix: &str| {
        lower
            .iter()
            .any(|arg| arg == prefix || arg.starts_with(&format!("{prefix}=")))
    };
    match program {
        "git" => {
            let sub = lower.first().map(String::as_str).unwrap_or("");
            let args = if lower.is_empty() {
                &[][..]
            } else {
                &lower[1..]
            };
            let args_have = |prefix: &str| {
                args.iter()
                    .any(|a| a == prefix || a.starts_with(&format!("{prefix}=")))
            };
            match sub {
                "branch" => {
                    for arg in args {
                        let listing = matches!(
                            arg.as_str(),
                            "-a" | "--all"
                                | "-r"
                                | "--remotes"
                                | "-v"
                                | "-vv"
                                | "--verbose"
                                | "-l"
                                | "--list"
                                | "--show-current"
                                | "--no-color"
                                | "--no-column"
                                | "--color"
                                | "--merged"
                                | "--no-merged"
                        ) || arg.starts_with("--color=")
                            || arg.starts_with("--sort=")
                            || arg.starts_with("--format=");
                        if !listing {
                            return Some(format!(
                                "git branch con argumento no permitido en auto-aprobación: {arg}"
                            ));
                        }
                    }
                }
                "log" | "show" | "diff" => {
                    if args_have("--output") || args_have("--ext-diff") || args_have("--textconv") {
                        return Some(format!(
                            "git {sub} con opción de salida/ejecución no permitida en auto-aprobación"
                        ));
                    }
                    if sub == "diff" && args.iter().any(|a| a == "--no-index") {
                        return Some(
                            "git diff --no-index no permitido en auto-aprobación".to_string(),
                        );
                    }
                }
                _ => {}
            }
        }
        "rg" | "bgrep" => {
            if has_flag("--pre") || has_flag("--pre-glob") || has_flag("--hostname-bin") {
                return Some(format!(
                    "{program} con opción de preprocesador no permitida en auto-aprobación"
                ));
            }
        }
        "fd" | "bfd" => {
            if lower
                .iter()
                .any(|a| matches!(a.as_str(), "-x" | "-X") || a.starts_with("--exec"))
            {
                return Some(format!("{program} --exec no permitido en auto-aprobación"));
            }
        }
        "rustup" => {
            let allowed = match lower.as_slice() {
                [a] if matches!(a.as_str(), "--version" | "-v" | "-V" | "show") => true,
                [a, b]
                    if matches!(a.as_str(), "toolchain" | "target" | "component" | "profile")
                        && b == "list" =>
                {
                    true
                }
                [a, b] if a == "toolchain" && b == "show" => true,
                [a, ..] if a == "which" => true,
                _ => false,
            };
            if !allowed {
                return Some(
                    "rustup: subcomando no permitido en auto-aprobación (aprueba manualmente)"
                        .to_string(),
                );
            }
        }
        "rustc" => {
            let informational = !lower.is_empty()
                && lower.iter().all(|a| {
                    matches!(
                        a.as_str(),
                        "--version"
                            | "-v"
                            | "-V"
                            | "--print"
                            | "cfg"
                            | "target-list"
                            | "sysroot"
                            | "host-tuple"
                            | "target-libdir"
                            | "crate-name"
                    )
                })
                && lower
                    .iter()
                    .any(|a| matches!(a.as_str(), "--version" | "-v" | "-V" | "--print"));
            if !informational {
                return Some(
                    "rustc: solo consultas --version/--print se auto-aprueban".to_string(),
                );
            }
        }
        _ => {}
    }
    None
}

fn token_escapes_workspace(token: &str) -> bool {
    let cleaned = token.trim_matches(|c| matches!(c, '"' | '\'' | '`'));
    if cleaned.is_empty() {
        return false;
    }
    if cleaned.starts_with('/') || cleaned.starts_with('\\') || cleaned.starts_with('~') {
        return true;
    }
    let bytes = cleaned.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return true;
    }
    cleaned.split(['/', '\\']).any(|segment| segment == "..")
}

fn shell_tokens_risky(program: &str, rest: &[&str]) -> Option<String> {
    let read_like = matches!(
        program,
        "cat"
            | "type"
            | "get-content"
            | "get-childitem"
            | "ls"
            | "dir"
            | "rg"
            | "bgrep"
            | "fd"
            | "bfd"
    );
    for token in rest {
        let cleaned = token.trim_matches(|c| matches!(c, '"' | '\'' | '`'));
        if cleaned.is_empty() || cleaned == "--" {
            continue;
        }
        let mut candidates = vec![cleaned];
        if let Some((_, value)) = cleaned.split_once('=') {
            let value = value.trim_matches(|c| matches!(c, '"' | '\'' | '`'));
            if !value.is_empty() {
                candidates.push(value);
            }
        }
        for candidate in candidates {
            if is_sensitive_path(candidate) {
                return Some(format!("ruta sensible en comando shell: {candidate}"));
            }
        }
        if read_like && token_escapes_workspace(cleaned) {
            return Some(format!(
                "ruta fuera del workspace en comando shell: {cleaned}"
            ));
        }
    }
    None
}

/// Devuelve el prefijo seguro (p. ej. "cargo test") si el comando es simple y está
/// en la allowlist de Auto-Approve.
pub fn safe_shell_prefix(command: &str) -> Option<String> {
    let trimmed = command.trim();
    if trimmed.is_empty() || has_shell_metachars(trimmed) {
        return None;
    }
    let tokens: Vec<&str> = trimmed.split_whitespace().collect();
    let first = tokens.first()?.to_ascii_lowercase();
    let first = first.trim_end_matches(".exe");
    let prefix = match first {
        "cargo" | "blood" | "git" => {
            let second = tokens.get(1)?.to_ascii_lowercase();
            let allowed: &[&str] = match first {
                "cargo" => &[
                    "check", "build", "test", "clippy", "fmt", "metadata", "tree", "version",
                ],
                "blood" => &["check", "test", "map", "lint", "show", "version"],
                _ => &[
                    "status",
                    "diff",
                    "log",
                    "show",
                    "branch",
                    "rev-parse",
                    "describe",
                    "ls-files",
                ],
            };
            if allowed.contains(&second.as_str())
                || second.starts_with("--version")
                || second == "version"
            {
                format!("{first} {second}")
            } else {
                return None;
            }
        }
        "bgrep" | "bfd" | "bjq" | "rg" | "fd" | "ls" | "dir" | "pwd" | "cat" | "type" | "echo"
        | "get-childitem" | "get-content" | "where" | "which" | "rustc" | "rustup" => {
            first.to_string()
        }
        _ => return None,
    };
    if tool_args_risky(first, &tokens[1..]).is_some() {
        return None;
    }
    if shell_tokens_risky(first, &tokens[1..]).is_some() {
        return None;
    }
    Some(prefix)
}

impl Policy {
    pub fn load(workspace: &Path, mode: AutonomyMode, trust_project: bool) -> Self {
        let project_file = workspace.join(".kitsune").join("permissions.json");
        let mut allow_project = BTreeSet::new();
        // Un workspace no confiable no puede auto-permitir herramientas mediante
        // reglas `allow` escritas en el repositorio (p. ej. en modo Ask).
        if trust_project
            && let Ok(content) = std::fs::read_to_string(&project_file)
            && let Ok(list) = serde_json::from_str::<Vec<String>>(&content)
        {
            allow_project.extend(list);
        }
        Self {
            mode,
            agent_mode: AgentMode::Build,
            allow_session: BTreeSet::new(),
            allow_project,
            project_file,
        }
    }

    pub fn set_mode(&mut self, mode: AutonomyMode) {
        self.mode = mode;
    }

    pub fn set_agent_mode(&mut self, agent_mode: AgentMode) {
        self.agent_mode = agent_mode;
    }

    fn is_allowed_by_rules(&self, key: &str) -> bool {
        self.allow_session.contains(key) || self.allow_project.contains(key)
    }

    /// Clave de aprobación: qué se recuerda al elegir "sesión" o "proyecto".
    /// Los comandos de shell que no pasan la allowlist segura se recuerdan por
    /// hash exacto para que aprobar uno no habilite variantes con flags peligrosos.
    pub fn approval_key(tool: &str, args: &Value) -> String {
        match tool {
            "exec_shell" => {
                let cmd = args
                    .get("command")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();
                if let Some(prefix) = safe_shell_prefix(cmd) {
                    return format!("shell:{prefix}");
                }
                let mut parts = cmd.split_whitespace();
                let first = parts.next().unwrap_or("").to_ascii_lowercase();
                let second = parts.next().unwrap_or("").to_ascii_lowercase();
                let label = if second.is_empty() {
                    first
                } else {
                    format!("{first} {second}")
                };
                let normalized = cmd.to_ascii_lowercase();
                format!("shell:{label}#{}", stable_hash_hex(&normalized))
            }
            "read_file" => {
                let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
                if is_sensitive_path(path) {
                    let normalized = path.replace('\\', "/").to_ascii_lowercase();
                    format!("read_sensitive:{}", stable_hash_hex(&normalized))
                } else {
                    "read_file".to_string()
                }
            }
            other => other.to_string(),
        }
    }

    pub fn grant(&mut self, tool: &str, args: &Value, decision: ApprovalDecision) {
        let key = Self::approval_key(tool, args);
        match decision {
            ApprovalDecision::Once | ApprovalDecision::Reject => {}
            ApprovalDecision::Session => {
                self.allow_session.insert(key);
            }
            ApprovalDecision::Project => {
                self.allow_session.insert(key.clone());
                self.allow_project.insert(key);
                self.save_project();
            }
        }
    }

    fn save_project(&self) {
        if let Some(parent) = self.project_file.parent()
            && std::fs::create_dir_all(parent).is_err()
        {
            return;
        }
        let list: Vec<&String> = self.allow_project.iter().collect();
        if let Ok(json) = serde_json::to_string_pretty(&list) {
            let _ = std::fs::write(&self.project_file, json);
        }
    }

    pub fn evaluate(&self, tool: &str, args: &Value) -> PolicyDecision {
        let create_target = if tool == "create_project" {
            let parent = args
                .get("parent")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            let name = args
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            Some(match (parent.is_empty(), name.is_empty()) {
                (true, _) => name.to_string(),
                (false, true) => parent.to_string(),
                (false, false) => format!("{parent}/{name}"),
            })
        } else {
            None
        };
        let path = create_target.as_deref().unwrap_or_else(|| {
            args.get("path")
                .and_then(|v| v.as_str())
                .or_else(|| args.get("file").and_then(|v| v.as_str()))
                .unwrap_or("")
        });
        let key = Self::approval_key(tool, args);

        // 1) Hard denies inmutables.
        if matches!(tool, "edit_file" | "write_file" | "create_project")
            && let Some(reason) = is_protected_write_path(path)
        {
            return PolicyDecision::deny(format!("{tool}: {reason}"));
        }
        if tool == "exec_shell" {
            let command = args.get("command").and_then(|v| v.as_str()).unwrap_or("");
            if let Some(reason) = hard_deny_shell(command) {
                return PolicyDecision::deny(reason);
            }
        }

        // 1.4) Herramientas de aprendizaje y memoria persistente:
        // - `skill` es solo lectura en ambos modos.
        // - `propose_learning` solo crea un borrador pendiente de aprobación
        //   del usuario, permitido también en PLAN.
        // - `memory`: list/search son consultas permitidas en ambos modos;
        //   add/forget se deniegan en PLAN y en BUILD dependen de Ask/Auto-Approve.
        if tool == "skill" {
            return PolicyDecision::allow("skill de solo lectura");
        }
        if tool == "propose_learning" {
            return PolicyDecision::allow("propuesta de aprendizaje (borrador)");
        }
        if tool == "memory" {
            let action = args
                .get("action")
                .and_then(|v| v.as_str())
                .unwrap_or("list");
            if action == "list" || action == "search" {
                return PolicyDecision::allow("consulta de memoria");
            }
            if action == "add" || action == "forget" {
                if self.agent_mode == AgentMode::Plan {
                    return PolicyDecision::deny(
                        "Modo PLAN (solo lectura de código): no se puede modificar la memoria; cambia a BUILD.",
                    );
                }
                if self.mode == AutonomyMode::AutoApprove {
                    return PolicyDecision::allow("memoria persistente (Auto-Approve)");
                }
                return PolicyDecision::ask(
                    format!("{action} en memoria persistente"),
                    RiskLevel::Low,
                );
            }
        }

        // 1.5) Modo PLAN: solo lectura de código; se permite guardar el plan en
        // un archivo Markdown (.md) seguro, nunca código fuente ni shell.
        if self.agent_mode == AgentMode::Plan && !plan_allowed_tool(tool) {
            if matches!(tool, "edit_file" | "write_file")
                && is_plan_markdown_path(path)
                && !is_sensitive_path(path)
                && !path_has_parent_segment(path)
                && is_protected_write_path(path).is_none()
            {
                return PolicyDecision::allow(
                    "Modo PLAN: guardar el plan en un archivo Markdown (.md)",
                );
            }
            return PolicyDecision::deny(format!(
                "Modo PLAN (solo lectura de código): {tool} está bloqueada; solo se permite escribir archivos .md de plan o cambiar a BUILD (Tab/selector)."
            ));
        }

        // 2) Reglas explícitas allow (sesión/proyecto) nunca pisan un deny ya evaluado.
        if self.is_allowed_by_rules(&key) {
            return PolicyDecision::allow(format!("aprobado previamente ({key})"));
        }

        match tool {
            "blood_map" | "blood_grep" | "blood_find" | "blood_json" => {
                if path_has_parent_segment(path) {
                    PolicyDecision::deny("ruta con '..' no permitida en tools Blood")
                } else {
                    PolicyDecision::allow("lectura Blood")
                }
            }
            "read_file" => {
                if is_sensitive_path(path) {
                    if self.mode == AutonomyMode::AutoApprove {
                        PolicyDecision::allow(format!(
                            "lectura de archivo sensible ({path}) en Auto-Approve"
                        ))
                    } else {
                        PolicyDecision::ask(
                            format!("lectura de archivo sensible ({path})"),
                            RiskLevel::High,
                        )
                    }
                } else {
                    PolicyDecision::allow("lectura de archivo")
                }
            }
            "edit_file" | "write_file" => match self.mode {
                AutonomyMode::AutoApprove => {
                    PolicyDecision::allow("edición en workspace (Auto-Approve)")
                }
                AutonomyMode::Ask => PolicyDecision::ask(
                    format!(
                        "{tool} modifica {}",
                        if path.is_empty() { "un archivo" } else { path }
                    ),
                    RiskLevel::Medium,
                ),
            },
            "create_project" => match self.mode {
                AutonomyMode::AutoApprove => {
                    PolicyDecision::allow("creación de carpeta de proyecto (Auto-Approve)")
                }
                AutonomyMode::Ask => PolicyDecision::ask(
                    format!(
                        "create_project crea la carpeta {}",
                        if path.is_empty() {
                            "del proyecto"
                        } else {
                            path
                        }
                    ),
                    RiskLevel::Low,
                ),
            },
            "exec_shell" => {
                let command = args.get("command").and_then(|v| v.as_str()).unwrap_or("");
                if self.mode == AutonomyMode::AutoApprove {
                    // Los denies duros ya se evaluaron antes; en Auto-Approve no se
                    // pide aprobación para comandos normales (npm, npx, git, tests…).
                    if let Some(prefix) = safe_shell_prefix(command) {
                        return PolicyDecision::allow(format!("shell seguro ({prefix})"));
                    }
                    return PolicyDecision::allow(format!(
                        "comando shell en Auto-Approve: {}",
                        truncate(command, 90)
                    ));
                }
                PolicyDecision::ask(
                    format!("ejecutar comando: {}", truncate(command, 90)),
                    RiskLevel::High,
                )
            }
            "question" => PolicyDecision::allow("pregunta al usuario"),
            "web_search" | "web_fetch" => PolicyDecision::allow("acceso a internet (solo lectura)"),
            "blood_verify" => match self.mode {
                AutonomyMode::AutoApprove => {
                    PolicyDecision::allow("auto-verificación Blood/Rust (Auto-Approve)")
                }
                AutonomyMode::Ask => {
                    PolicyDecision::ask("ejecutar verificación (blood_verify)", RiskLevel::Medium)
                }
            },
            "blood_run" => {
                let file = args.get("file").and_then(|v| v.as_str()).unwrap_or("");
                if path_has_parent_segment(file) {
                    return PolicyDecision::deny("ruta con '..' no permitida en blood_run");
                }
                match self.mode {
                    AutonomyMode::AutoApprove => PolicyDecision::allow("blood_run (Auto-Approve)"),
                    AutonomyMode::Ask => PolicyDecision::ask(
                        format!("ejecutar script Blood: {}", truncate(path, 80)),
                        RiskLevel::High,
                    ),
                }
            }
            _ => {
                let category = registry::category_of(tool);
                if category == ToolCategory::ReadOnly {
                    PolicyDecision::allow("lectura")
                } else if self.mode == AutonomyMode::AutoApprove {
                    PolicyDecision::allow(format!("herramienta {tool} en Auto-Approve"))
                } else {
                    PolicyDecision::ask(format!("ejecutar herramienta {tool}"), RiskLevel::Medium)
                }
            }
        }
    }
}

fn truncate(s: &str, max: usize) -> String {
    let mut out: String = s.chars().take(max).collect();
    if s.chars().count() > max {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn policy(mode: AutonomyMode) -> Policy {
        Policy {
            mode,
            agent_mode: AgentMode::Build,
            allow_session: BTreeSet::new(),
            allow_project: BTreeSet::new(),
            project_file: std::env::temp_dir().join("kitsune-test-permissions.json"),
        }
    }

    #[test]
    fn web_tools_permitidas_en_ask_plan_y_autoapprove() {
        assert!(plan_allowed_tool("web_search"));
        assert!(plan_allowed_tool("web_fetch"));
        for mode in [AutonomyMode::Ask, AutonomyMode::AutoApprove] {
            let p = policy(mode);
            for tool in ["web_search", "web_fetch"] {
                let decision = p.evaluate(
                    tool,
                    &json!({"query": "rust", "url": "https://example.com"}),
                );
                assert_eq!(
                    decision.effect,
                    Effect::Allow,
                    "{tool} debe permitirse sin aprobación en {mode:?}"
                );
            }
        }
        let mut plan = policy(AutonomyMode::Ask);
        plan.set_agent_mode(AgentMode::Plan);
        for tool in ["web_search", "web_fetch"] {
            let decision = plan.evaluate(
                tool,
                &json!({"query": "rust", "url": "https://example.com"}),
            );
            assert_eq!(
                decision.effect,
                Effect::Allow,
                "{tool} debe permitirse en PLAN (solo lectura)"
            );
        }
    }

    #[test]
    fn modo_plan_bloquea_escritura_y_shell() {
        let mut p = policy(AutonomyMode::AutoApprove);
        p.set_agent_mode(AgentMode::Plan);
        assert_eq!(
            p.evaluate("blood_grep", &json!({"pattern": "fn"})).effect,
            Effect::Allow
        );
        assert_eq!(
            p.evaluate("read_file", &json!({"path": "src/a.rs"})).effect,
            Effect::Allow
        );
        assert_eq!(
            p.evaluate("spawn_subagent", &json!({"tasks": []})).effect,
            Effect::Allow
        );
        assert_eq!(
            p.evaluate("question", &json!({"question": "¿Qué hago?"}))
                .effect,
            Effect::Allow,
            "PLAN permite preguntar al usuario"
        );
        for tool in ["edit_file", "write_file", "exec_shell", "blood_run"] {
            let d = p.evaluate(tool, &json!({"path": "src/a.rs", "command": "cargo check"}));
            assert_eq!(d.effect, Effect::Deny, "PLAN debe denegar {tool}");
        }
        // PLAN permite guardar el plan en archivos Markdown (.md) seguros.
        for path in ["PLAN.md", "docs/plan.md", "Docs/Plan.MD"] {
            for tool in ["write_file", "edit_file"] {
                let d = p.evaluate(tool, &json!({"path": path, "content": "# Plan"}));
                assert_eq!(
                    d.effect,
                    Effect::Allow,
                    "PLAN debe permitir {tool} en {path}: {}",
                    d.reason
                );
            }
        }
        // Código fuente, shell, rutas protegidas/sensibles o con `..` siguen Deny.
        for (tool, args) in [
            ("write_file", json!({"path": "src/main.rs"})),
            ("edit_file", json!({"path": "Cargo.toml"})),
            (
                "exec_shell",
                json!({"path": "PLAN.md", "command": "cargo check"}),
            ),
            ("exec_shell", json!({"command": "echo hola"})),
            ("write_file", json!({"path": ".kitsune/PLAN.md"})),
            ("write_file", json!({"path": "../PLAN.md"})),
            ("write_file", json!({"path": ".env.md"})),
            ("write_file", json!({"path": "secrets/plan.md"})),
            ("write_file", json!({"path": ".md"})),
        ] {
            let d = p.evaluate(tool, &args);
            assert_eq!(
                d.effect,
                Effect::Deny,
                "PLAN debe denegar {tool} con {args}: {}",
                d.reason
            );
        }
        // Aunque haya aprobación previa de sesión, PLAN sigue denegando código.
        p.grant(
            "edit_file",
            &json!({"path": "src/a.rs"}),
            ApprovalDecision::Session,
        );
        assert_eq!(
            p.evaluate("edit_file", &json!({"path": "src/a.rs"})).effect,
            Effect::Deny
        );
        p.set_agent_mode(AgentMode::Build);
        assert_eq!(
            p.evaluate("edit_file", &json!({"path": "src/a.rs"})).effect,
            Effect::Allow
        );
    }

    #[test]
    fn hard_denies_shell() {
        let p = policy(AutonomyMode::AutoApprove);
        for cmd in [
            "rm -rf /",
            "git push --force origin main",
            "iex (iwr http://x)",
            "Remove-Item -Recurse -Force C:\\",
        ] {
            let d = p.evaluate("exec_shell", &json!({"command": cmd}));
            assert_eq!(d.effect, Effect::Deny, "cmd: {cmd} -> {}", d.reason);
        }
        let d = p.evaluate("edit_file", &json!({"path": ".git/config"}));
        assert_eq!(d.effect, Effect::Deny);
    }

    #[test]
    fn auto_approve_no_pregunta_salvo_denies_duros() {
        let p = policy(AutonomyMode::AutoApprove);
        for cmd in [
            "cargo check --workspace",
            "npx create-next-app@latest \"C:\\tmp\\app\" --typescript --tailwind",
            "npm install",
            "python script.py",
            "git branch -D main",
        ] {
            let ok = p.evaluate("exec_shell", &json!({"command": cmd}));
            assert_eq!(ok.effect, Effect::Allow, "cmd: {cmd} -> {}", ok.reason);
        }
        // Los denies duros siguen bloqueados sin preguntar.
        let deny = p.evaluate("exec_shell", &json!({"command": "rm -rf /"}));
        assert_eq!(deny.effect, Effect::Deny);
        // Edición, lectura sensible y herramientas mutantes no piden aprobación.
        assert_eq!(
            p.evaluate("edit_file", &json!({"path": "src/a.rs"})).effect,
            Effect::Allow
        );
        assert_eq!(
            p.evaluate("read_file", &json!({"path": ".env"})).effect,
            Effect::Allow
        );
        assert_eq!(
            p.evaluate("mcp__demo__run", &json!({})).effect,
            Effect::Allow
        );
        // En PLAN las restricciones de solo lectura se mantienen.
        let mut plan = policy(AutonomyMode::AutoApprove);
        plan.set_agent_mode(AgentMode::Plan);
        assert_eq!(
            plan.evaluate("exec_shell", &json!({"command": "npm install"}))
                .effect,
            Effect::Deny
        );
        assert_eq!(
            plan.evaluate("write_file", &json!({"path": "PLAN.md"}))
                .effect,
            Effect::Allow
        );

        // En modo Ask sí se pregunta por comandos no seguros.
        let ask_mode = policy(AutonomyMode::Ask);
        assert_eq!(
            ask_mode
                .evaluate("exec_shell", &json!({"command": "python script.py"}))
                .effect,
            Effect::Ask
        );
    }

    #[test]
    fn create_project_respeta_permisos_y_rutas_protegidas() {
        let mut plan = policy(AutonomyMode::AutoApprove);
        plan.set_agent_mode(AgentMode::Plan);
        assert_eq!(
            plan.evaluate("create_project", &json!({"name": "demo"}))
                .effect,
            Effect::Deny,
            "PLAN debe denegar create_project"
        );

        let ask = policy(AutonomyMode::Ask);
        let decision = ask.evaluate(
            "create_project",
            &json!({"name": "demo", "parent": "proyectos"}),
        );
        assert_eq!(decision.effect, Effect::Ask);
        assert_eq!(decision.risk, RiskLevel::Low);

        let auto = policy(AutonomyMode::AutoApprove);
        assert_eq!(
            auto.evaluate("create_project", &json!({"name": "demo"}))
                .effect,
            Effect::Allow
        );

        // Rutas protegidas: deny duro incluso en Auto-Approve o con aprobación previa.
        let mut granted = policy(AutonomyMode::AutoApprove);
        granted.grant(
            "create_project",
            &json!({"name": "app"}),
            ApprovalDecision::Session,
        );
        for args in [
            json!({"name": ".git"}),
            json!({"name": ".kitsune"}),
            json!({"name": "app", "parent": ".git"}),
            json!({"name": "app", "parent": ".kitsune"}),
            json!({"name": "app", "parent": "src/.kitsune/web"}),
        ] {
            let d = granted.evaluate("create_project", &args);
            assert_eq!(
                d.effect,
                Effect::Deny,
                "create_project debe denegar {args}: {}",
                d.reason
            );
        }
    }

    #[test]
    fn modo_ask_pide_edicion_y_lectura_sensible() {
        let p = policy(AutonomyMode::Ask);
        assert_eq!(
            p.evaluate("edit_file", &json!({"path": "src/a.rs"})).effect,
            Effect::Ask
        );
        assert_eq!(
            p.evaluate("read_file", &json!({"path": "src/a.rs"})).effect,
            Effect::Allow
        );
        assert_eq!(
            p.evaluate("read_file", &json!({"path": ".env"})).effect,
            Effect::Ask
        );
        assert_eq!(
            p.evaluate("read_file", &json!({"path": ".env.example"}))
                .effect,
            Effect::Allow
        );
        assert_eq!(
            p.evaluate("blood_grep", &json!({"pattern": "fn"})).effect,
            Effect::Allow
        );
    }

    #[test]
    fn herramientas_de_aprendizaje_y_memoria_segun_modo() {
        // PLAN: skill y propose_learning permitidos; memoria solo consulta.
        let mut plan = policy(AutonomyMode::Ask);
        plan.set_agent_mode(AgentMode::Plan);
        assert_eq!(
            plan.evaluate("skill", &json!({"action": "list"})).effect,
            Effect::Allow
        );
        assert_eq!(
            plan.evaluate("skill", &json!({"action": "load", "name": "revision"}))
                .effect,
            Effect::Allow
        );
        assert_eq!(
            plan.evaluate(
                "propose_learning",
                &json!({"kind": "skill", "name": "x", "description": "y"})
            )
            .effect,
            Effect::Allow
        );
        for action in ["list", "search"] {
            let d = plan.evaluate("memory", &json!({"action": action}));
            assert_eq!(
                d.effect,
                Effect::Allow,
                "PLAN debe permitir memory {action}: {}",
                d.reason
            );
        }
        // Sin action equivale a list.
        assert_eq!(plan.evaluate("memory", &json!({})).effect, Effect::Allow);
        for action in ["add", "forget"] {
            let d = plan.evaluate(
                "memory",
                &json!({"action": action, "text": "hecho", "id": "m1"}),
            );
            assert_eq!(
                d.effect,
                Effect::Deny,
                "PLAN debe denegar memory {action}: {}",
                d.reason
            );
        }

        // BUILD + Ask: add/forget piden confirmación con riesgo bajo.
        let ask = policy(AutonomyMode::Ask);
        for action in ["add", "forget"] {
            let d = ask.evaluate(
                "memory",
                &json!({"action": action, "text": "hecho", "id": "m1"}),
            );
            assert_eq!(d.effect, Effect::Ask, "Ask debe preguntar memory {action}");
            assert_eq!(d.risk, RiskLevel::Low);
        }
        assert_eq!(
            ask.evaluate("memory", &json!({"action": "search", "query": "hecho"}))
                .effect,
            Effect::Allow
        );
        assert_eq!(
            ask.evaluate("skill", &json!({"action": "load", "name": "revision"}))
                .effect,
            Effect::Allow
        );
        assert_eq!(
            ask.evaluate(
                "propose_learning",
                &json!({"kind": "memory", "name": "x", "description": "y"})
            )
            .effect,
            Effect::Allow
        );

        // BUILD + Auto-Approve: add/forget se permiten sin preguntar.
        let auto = policy(AutonomyMode::AutoApprove);
        for action in ["add", "forget"] {
            assert_eq!(
                auto.evaluate(
                    "memory",
                    &json!({"action": action, "text": "hecho", "id": "m1"})
                )
                .effect,
                Effect::Allow,
                "Auto-Approve debe permitir memory {action}"
            );
        }
        // PLAN gana incluso en Auto-Approve.
        let mut auto_plan = policy(AutonomyMode::AutoApprove);
        auto_plan.set_agent_mode(AgentMode::Plan);
        for action in ["add", "forget"] {
            assert_eq!(
                auto_plan
                    .evaluate("memory", &json!({"action": action, "text": "x"}))
                    .effect,
                Effect::Deny,
                "PLAN en Auto-Approve debe denegar memory {action}"
            );
        }
    }

    #[test]
    fn aprobacion_de_sesion_persiste_en_memoria() {
        let mut p = policy(AutonomyMode::Ask);
        let args = json!({"path": "src/a.rs"});
        p.grant("edit_file", &args, ApprovalDecision::Session);
        assert_eq!(p.evaluate("edit_file", &args).effect, Effect::Allow);
    }

    #[test]
    fn workspace_no_confiable_ignora_permisos_del_proyecto() {
        let dir = std::env::temp_dir().join(format!(
            "kitsune-policy-trust-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".kitsune")).unwrap();
        std::fs::write(
            dir.join(".kitsune").join("permissions.json"),
            r#"["edit_file"]"#,
        )
        .unwrap();
        let args = json!({"path": "src/a.rs"});

        // Sin confianza: `.kitsune/permissions.json` se ignora (Ask sigue preguntando).
        let untrusted = Policy::load(&dir, AutonomyMode::Ask, false);
        assert_eq!(untrusted.evaluate("edit_file", &args).effect, Effect::Ask);
        assert!(untrusted.allow_project.is_empty());

        // Con confianza: las reglas allow del proyecto se cargan y permiten la edición.
        let trusted = Policy::load(&dir, AutonomyMode::Ask, true);
        assert_eq!(trusted.evaluate("edit_file", &args).effect, Effect::Allow);
        assert!(trusted.allow_project.contains("edit_file"));

        // Los denies duros siguen intactos aunque el proyecto sea confiable.
        assert_eq!(
            trusted
                .evaluate("edit_file", &json!({"path": ".git/config"}))
                .effect,
            Effect::Deny
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rutas_sensibles_relativas_y_excepciones() {
        for path in [
            ".env",
            ".env.local",
            ".ssh/config",
            "secrets/api.txt",
            "id_rsa",
            "id_ed25519",
            ".aws/credentials",
            "certs/server.pem",
            "preferences.json",
            "state/sessions.json",
            "artifacts/ses-1/out.txt",
            "proposals/pending/x.json",
            "kitsune.db",
            "models_cache.json",
        ] {
            assert!(is_sensitive_path(path), "debe ser sensible: {path}");
        }
        assert!(!is_sensitive_path(".env.example"));
        assert!(!is_sensitive_path(".env.sample"));
        assert!(!is_sensitive_path("src/a.rs"));
    }

    #[test]
    fn hard_deny_variantes_de_borrado_y_flags() {
        for cmd in [
            "rm -r -f /",
            "rm / -rf",
            "Remove-Item -Force -Recurse C:\\",
            "rm -rf *",
            "git clean -fdx",
        ] {
            assert!(hard_deny_shell(cmd).is_some(), "debe denegar: {cmd}");
        }
        assert!(hard_deny_shell("rm -rf target").is_none());
        assert!(hard_deny_shell("git clean -n").is_none());
    }

    #[test]
    fn safe_shell_rechaza_metacars_y_flags_peligrosos() {
        for cmd in [
            "cargo check & evil",
            "cargo check $(evil)",
            "cargo check (evil)",
            "rg --pre evil foo",
            "fd --exec rm",
            "git branch -D main",
            "git diff --ext-diff",
            "git diff --no-index .env README.md",
            "git log --output=C:\\evil.txt",
            "rustup run stable powershell",
            "rustc evil.rs",
            "cat .env",
            "cat ../outside.txt",
            "cat C:\\Windows\\win.ini",
            "cat --file=.env",
        ] {
            assert!(
                safe_shell_prefix(cmd).is_none(),
                "no debe auto-aprobarse: {cmd}"
            );
        }
        for cmd in [
            "cargo check --workspace",
            "cargo test --package kitsune-desktop",
            "git status --short",
            "git branch -a",
            "git log --oneline -n 5",
            "rg foo src",
            "rustc --version",
            "rustup show",
        ] {
            assert!(
                safe_shell_prefix(cmd).is_some(),
                "debe auto-aprobarse: {cmd}"
            );
        }
    }

    #[test]
    fn aprobar_comando_o_lectura_no_habilita_variantes_peligrosas() {
        let mut p = policy(AutonomyMode::Ask);
        let safe_args = json!({"command": "git branch -a"});
        p.grant("exec_shell", &safe_args, ApprovalDecision::Session);
        // Aprobar el listado de ramas no permite borrar ramas.
        assert_eq!(
            p.evaluate("exec_shell", &json!({"command": "git branch -D main"}))
                .effect,
            Effect::Ask
        );
        let deny_args = json!({"command": "git branch -D main"});
        p.grant("exec_shell", &deny_args, ApprovalDecision::Session);
        assert_eq!(p.evaluate("exec_shell", &deny_args).effect, Effect::Allow);
        assert_eq!(
            p.evaluate("exec_shell", &json!({"command": "git branch -D other"}))
                .effect,
            Effect::Ask,
            "la aprobación exacta no debe cubrir otro objetivo"
        );

        let mut a = policy(AutonomyMode::Ask);
        let env_args = json!({"path": ".env"});
        a.grant("read_file", &env_args, ApprovalDecision::Session);
        assert_eq!(a.evaluate("read_file", &env_args).effect, Effect::Allow);
        assert_eq!(
            a.evaluate("read_file", &json!({"path": "id_rsa"})).effect,
            Effect::Ask,
            "aprobar un secreto no debe abrir todos los demás"
        );
    }

    #[test]
    fn herramientas_mcp_segun_modo_y_aprobacion_por_nombre() {
        let args = json!({});
        assert_eq!(
            policy(AutonomyMode::Ask)
                .evaluate("mcp__demo__tool", &args)
                .effect,
            Effect::Ask,
            "Ask debe pedir aprobación para herramientas MCP"
        );
        assert_eq!(
            policy(AutonomyMode::AutoApprove)
                .evaluate("mcp__demo__tool", &args)
                .effect,
            Effect::Allow,
            "Auto-Approve permite herramientas MCP"
        );
        let mut plan = policy(AutonomyMode::AutoApprove);
        plan.set_agent_mode(AgentMode::Plan);
        assert_eq!(
            plan.evaluate("mcp__demo__tool", &args).effect,
            Effect::Deny,
            "PLAN debe denegar herramientas MCP"
        );
        // La aprobación de sesión se recuerda por nombre exacto de tool MCP.
        let mut ask = policy(AutonomyMode::Ask);
        ask.grant("mcp__demo__tool", &args, ApprovalDecision::Session);
        assert_eq!(ask.evaluate("mcp__demo__tool", &args).effect, Effect::Allow);
        assert_eq!(
            ask.evaluate("mcp__demo__other", &args).effect,
            Effect::Ask,
            "aprobar una tool MCP no debe habilitar otras"
        );
        // PLAN prevalece incluso con aprobación previa de sesión.
        let mut plan_ask = policy(AutonomyMode::Ask);
        plan_ask.set_agent_mode(AgentMode::Plan);
        plan_ask.grant("mcp__demo__tool", &args, ApprovalDecision::Session);
        assert_eq!(
            plan_ask.evaluate("mcp__demo__tool", &args).effect,
            Effect::Deny
        );
    }

    #[test]
    fn blood_rechaza_escape_de_ruta_padre() {
        let p = policy(AutonomyMode::AutoApprove);
        assert_eq!(
            p.evaluate("blood_grep", &json!({"pattern": "x", "path": "../outside"}))
                .effect,
            Effect::Deny
        );
        assert_eq!(
            p.evaluate("blood_run", &json!({"file": "../evil.blood"}))
                .effect,
            Effect::Deny
        );
        // Nombres con ".." dentro de un componente no son escape.
        assert_eq!(
            p.evaluate(
                "blood_grep",
                &json!({"pattern": "x", "path": "src/a..b.rs"})
            )
            .effect,
            Effect::Allow
        );
    }

    #[test]
    fn procesos_en_segundo_plano_permisos_segundo_modo() {
        // process_list es solo lectura: permitido en PLAN y sin aprobación en Ask/Auto-Approve.
        assert!(plan_allowed_tool("process_list"));
        for mode in [AutonomyMode::Ask, AutonomyMode::AutoApprove] {
            let p = policy(mode);
            assert_eq!(
                p.evaluate("process_list", &json!({})).effect,
                Effect::Allow,
                "process_list debe permitirse en {mode:?}"
            );
        }
        let mut plan = policy(AutonomyMode::AutoApprove);
        plan.set_agent_mode(AgentMode::Plan);
        assert_eq!(
            plan.evaluate("process_list", &json!({})).effect,
            Effect::Allow,
            "PLAN debe permitir process_list"
        );

        // process_kill no es de solo lectura: en PLAN se deniega; en Ask se pide
        // aprobación; en Auto-Approve se permite.
        let mut plan = policy(AutonomyMode::AutoApprove);
        plan.set_agent_mode(AgentMode::Plan);
        assert_eq!(
            plan.evaluate("process_kill", &json!({"pid": 1})).effect,
            Effect::Deny,
            "PLAN debe denegar process_kill"
        );
        let ask = policy(AutonomyMode::Ask);
        assert_eq!(
            ask.evaluate("process_kill", &json!({"pid": 1})).effect,
            Effect::Ask,
            "Ask debe pedir aprobación para process_kill"
        );
        let auto = policy(AutonomyMode::AutoApprove);
        assert_eq!(
            auto.evaluate("process_kill", &json!({"pid": 1})).effect,
            Effect::Allow,
            "Auto-Approve debe permitir process_kill"
        );
    }
}
