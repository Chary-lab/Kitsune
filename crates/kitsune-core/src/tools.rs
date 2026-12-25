//! Herramientas del agente (H1: configuración, catálogo, manifiesto y doctor).
//!
//! Las herramientas Blood (`grep`, `glob`, `json_query`, `disk_usage`,
//! `code_stats`) se implementan en H2 dentro de `tools/`, invocando los
//! binarios empaquetados como subprocesos. Aquí viven ya las piezas que no
//! cambian: configuración, catálogo visible y verificación del manifiesto.

pub mod adapters;
pub mod args;
pub mod blood;
pub mod extras;
pub mod fs;
pub mod process;
pub mod resolve;
pub mod shell;
pub mod shims;

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::permissions::{Decision, PermissionPolicy, PermissionRequest};
use crate::tools::args::{arg_bool, arg_str, arg_u64, truncate_text};
use crate::tools::resolve::is_available;
use crate::{ContentBlock, ToolMeta, ToolOutput};

/// Backend de resolución de herramientas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ToolBackend {
    /// Blood empaquetado → binario del sistema → fallback Rust (propuesta).
    #[default]
    Auto,
    /// Solo binarios Blood.
    Blood,
    /// Solo implementaciones Rust.
    Rust,
}

impl ToolBackend {
    pub fn as_str(self) -> &'static str {
        match self {
            ToolBackend::Auto => "auto",
            ToolBackend::Blood => "blood",
            ToolBackend::Rust => "rust",
        }
    }
}

/// Configuración de herramientas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolsConfig {
    pub backend: ToolBackend,
    /// Shims activos en el `PATH` de la shell del agente.
    pub shims: Vec<String>,
    pub max_output_bytes: usize,
}

impl Default for ToolsConfig {
    fn default() -> Self {
        Self {
            backend: ToolBackend::Auto,
            shims: vec!["rg".to_string(), "fd".to_string(), "du".to_string()],
            max_output_bytes: 65_536,
        }
    }
}

/// Códigos de error de dominio de herramientas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ToolErrorCode {
    NotFound,
    InvalidArgs,
    Timeout,
    Cancelled,
    TooLarge,
    BinaryFile,
    NotAllowed,
    ToolUnavailable,
    ExecFailed,
    NonzeroExit,
    ParseError,
}

/// Error de herramienta accionable para el modelo.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolError {
    pub code: ToolErrorCode,
    pub message: String,
    pub retryable: bool,
}

impl ToolError {
    pub fn new(code: ToolErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            retryable: matches!(code, ToolErrorCode::Timeout | ToolErrorCode::ExecFailed),
        }
    }
}

impl fmt::Display for ToolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.code, self.message)
    }
}

impl std::error::Error for ToolError {}

/// Entrada de un binario en el manifiesto.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BinaryEntry {
    pub file: String,
    pub source: String,
    #[serde(default)]
    pub entry: Option<String>,
    pub version: String,
    #[serde(default)]
    pub sha256: String,
    #[serde(default)]
    pub compat: Option<String>,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub shim: Option<String>,
}

/// Binarios de una plataforma.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct TargetBinaries {
    #[serde(default)]
    pub triple: String,
    #[serde(default)]
    pub generated_at: Option<String>,
    #[serde(default)]
    pub binaries: BTreeMap<String, BinaryEntry>,
}

/// Contenido de `blood-tools.lock.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockManifest {
    pub schema: u32,
    pub blood_toolchain: String,
    #[serde(default)]
    pub blood_commit: String,
    #[serde(default)]
    pub targets: BTreeMap<String, TargetBinaries>,
}

impl LockManifest {
    /// Carga el manifiesto desde disco.
    pub fn load(path: &Path) -> Result<Self, ToolError> {
        let data = std::fs::read_to_string(path).map_err(|error| {
            ToolError::new(
                ToolErrorCode::NotFound,
                format!("No se pudo leer el manifiesto {}: {error}", path.display()),
            )
        })?;
        serde_json::from_str(&data).map_err(|error| {
            ToolError::new(
                ToolErrorCode::InvalidArgs,
                format!("Manifiesto inválido {}: {error}", path.display()),
            )
        })
    }

    /// Carga el manifiesto reutilizando el último parseo en este proceso si el
    /// archivo no cambió (misma ruta, tamaño y mtime). Pensado para la
    /// resolución caliente de binarios Blood; `load` sigue leyendo siempre de
    /// disco (doctor y tests usan `load`).
    pub fn load_cached(path: &Path) -> Result<Self, ToolError> {
        #[derive(Debug, Clone, PartialEq, Eq)]
        struct CacheKey {
            path: PathBuf,
            len: u64,
            modified: Option<std::time::SystemTime>,
        }
        static CACHE: std::sync::OnceLock<std::sync::Mutex<Option<(CacheKey, LockManifest)>>> =
            std::sync::OnceLock::new();
        let meta = std::fs::metadata(path).map_err(|error| {
            ToolError::new(
                ToolErrorCode::NotFound,
                format!("No se pudo leer el manifiesto {}: {error}", path.display()),
            )
        })?;
        let key = CacheKey {
            path: path.to_path_buf(),
            len: meta.len(),
            modified: meta.modified().ok(),
        };
        let cache = CACHE.get_or_init(|| std::sync::Mutex::new(None));
        if let Ok(guard) = cache.lock() {
            if let Some((cached_key, manifest)) = guard.as_ref() {
                if *cached_key == key {
                    return Ok(manifest.clone());
                }
            }
        }
        let manifest = Self::load(path)?;
        if let Ok(mut guard) = cache.lock() {
            *guard = Some((key, manifest.clone()));
        }
        Ok(manifest)
    }
}

/// Estado de un binario tras el doctor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BinaryState {
    Ready,
    Missing,
    HashMismatch,
}

/// Resultado del doctor para un binario.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BinaryReport {
    pub name: String,
    pub file: String,
    pub version: String,
    pub source: String,
    pub required: bool,
    pub shim: Option<String>,
    pub state: BinaryState,
    pub path: Option<String>,
    pub hash_ok: Option<bool>,
    pub detail: String,
}

/// Resultado completo de `kitsune doctor`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DoctorReport {
    pub platform: String,
    pub manifest_path: Option<String>,
    pub blood_toolchain: String,
    pub binaries: Vec<BinaryReport>,
}

/// Descripción de herramienta visible al modelo y a la CLI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolDescriptor {
    pub name: &'static str,
    pub description: &'static str,
    pub implementation: &'static str,
    pub available: bool,
}

/// Alias de herramientas (estilo DSH) hacia su nombre canónico.
pub fn canonical_tool_name(name: &str) -> &str {
    match name {
        "read_file" => "read",
        "write_file" => "write",
        "edit_file" => "edit",
        "grep_search" => "grep",
        "exec_shell" => "shell",
        other => other,
    }
}

/// Catálogo de herramientas del agente con disponibilidad real.
pub fn catalog() -> Vec<ToolDescriptor> {
    vec![
        ToolDescriptor {
            name: "grep",
            description: "Busca con bgrep (rg) en el workspace: regex, filtros de tipo/glob y contexto.",
            implementation: "blood:bgrep",
            available: false,
        },
        ToolDescriptor {
            name: "glob",
            description: "Lista archivos con bfd (fd): patrones, extensión, tipo, profundidad y filtros.",
            implementation: "blood:bfd",
            available: false,
        },
        ToolDescriptor {
            name: "json_query",
            description: "Consulta JSON con bjq (jq 1.8): filtro y archivos del workspace en modo lectura.",
            implementation: "blood:bjq",
            available: false,
        },
        ToolDescriptor {
            name: "disk_usage",
            description: "Analiza uso de disco con bdu: mayores entradas, extensiones y totales.",
            implementation: "blood:bdu",
            available: false,
        },
        ToolDescriptor {
            name: "code_stats",
            description: "Cuenta líneas por lenguaje con blood-loc (tokei) en JSON.",
            implementation: "blood:blood-loc",
            available: false,
        },
        ToolDescriptor {
            name: "diff",
            description: "Compara dos archivos del workspace con bdiff o el motor Rust y devuelve el diff unificado.",
            implementation: "blood:bdiff / rust:diff",
            available: false,
        },
        ToolDescriptor {
            name: "csv_query",
            description: "Consulta CSV/TSV con bcsv: headers, count, stats, select, filter, slice o to-json.",
            implementation: "blood:bcsv",
            available: false,
        },
        ToolDescriptor {
            name: "toml_query",
            description: "Consulta un archivo TOML con btoml (JSON completo o una clave con --get).",
            implementation: "blood:btoml",
            available: false,
        },
        ToolDescriptor {
            name: "shell",
            description: "Ejecuta un comando en la shell del workspace; rg/fd/du/jq/awk usan Blood.",
            implementation: "rust:shell",
            available: false,
        },
        ToolDescriptor {
            name: "read",
            description: "Lee un archivo por rangos de línea con números y metadatos.",
            implementation: "rust:fs",
            available: false,
        },
        ToolDescriptor {
            name: "write",
            description: "Crea o sobrescribe un archivo del workspace (requiere permiso).",
            implementation: "rust:fs",
            available: false,
        },
        ToolDescriptor {
            name: "edit",
            description: "Reemplazo exacto de texto en un archivo; falla si no es único sin replace_all.",
            implementation: "rust:fs",
            available: false,
        },
        ToolDescriptor {
            name: "list_dir",
            description: "Lista un directorio del workspace con profundidad configurable (D S H estilo list_dir).",
            implementation: "rust:fs",
            available: false,
        },
        ToolDescriptor {
            name: "process",
            description: "Lista, consulta la salida o termina procesos en segundo plano de la shell del agente.",
            implementation: "rust:process",
            available: false,
        },
        ToolDescriptor {
            name: "blood_run",
            description: "Compila y ejecuta un script .blood del workspace con el compilador Blood local.",
            implementation: "blood:run",
            available: false,
        },
        ToolDescriptor {
            name: "blood_test",
            description: "Ejecuta los tests Blood de un paquete o archivo del workspace (motor VM o nativo).",
            implementation: "blood:test",
            available: false,
        },
        ToolDescriptor {
            name: "read_file",
            description: "Alias de read (estilo DSH): lee un archivo por rangos de línea.",
            implementation: "rust:fs",
            available: false,
        },
        ToolDescriptor {
            name: "write_file",
            description: "Alias de write (estilo DSH): crea o sobrescribe un archivo del workspace.",
            implementation: "rust:fs",
            available: false,
        },
        ToolDescriptor {
            name: "edit_file",
            description: "Alias de edit (estilo DSH): reemplazo exacto de texto con diff.",
            implementation: "rust:fs",
            available: false,
        },
        ToolDescriptor {
            name: "grep_search",
            description: "Alias de grep (estilo DSH): búsqueda regex con bgrep.",
            implementation: "blood:bgrep",
            available: false,
        },
        ToolDescriptor {
            name: "exec_shell",
            description: "Alias de shell (estilo DSH): comando con salida en vivo, timeout y segundo plano.",
            implementation: "rust:shell",
            available: false,
        },
    ]
}

/// Clave de plataforma usada en el manifiesto.
pub fn platform_key() -> &'static str {
    if cfg!(target_os = "windows") {
        "windows-x64"
    } else if cfg!(target_os = "macos") {
        "macos-arm64"
    } else {
        "linux-x64"
    }
}

/// Directorio donde viven los binarios de una plataforma.
pub fn resources_blood_dir(platform: &str) -> PathBuf {
    PathBuf::from("resources")
        .join("blood-tools")
        .join(platform)
}

/// Candidatos de manifiesto en orden de preferencia.
pub fn manifest_candidates() -> Vec<PathBuf> {
    let platform = platform_key();
    let mut candidates = Vec::new();
    if let Ok(dir) = std::env::var("KITSUNE_BLOOD_TOOLS_DIR") {
        if !dir.trim().is_empty() {
            candidates.push(PathBuf::from(dir).join("blood-tools.lock.json"));
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(
                dir.join(resources_blood_dir(platform))
                    .join("blood-tools.lock.json"),
            );
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(
            cwd.join(resources_blood_dir(platform))
                .join("blood-tools.lock.json"),
        );
        candidates.push(cwd.join("blood-tools.lock.json"));
    }
    if let Some(root) = repo_root() {
        candidates.push(
            root.join(resources_blood_dir(platform))
                .join("blood-tools.lock.json"),
        );
        candidates.push(root.join("blood-tools.lock.json"));
    }
    candidates
}

/// Raíz del workspace en desarrollo (`crates/kitsune-core/../..`).
pub fn repo_root() -> Option<PathBuf> {
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    crate_dir.parent()?.parent().map(|path| path.to_path_buf())
}

/// Busca el primer manifiesto existente.
pub fn find_manifest() -> Option<PathBuf> {
    manifest_candidates()
        .into_iter()
        .find(|candidate| candidate.is_file())
}

/// Directorios donde buscar binarios empaquetados (en orden).
pub fn binary_search_dirs(platform: &str) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(dir) = std::env::var("KITSUNE_BLOOD_TOOLS_DIR") {
        if !dir.trim().is_empty() {
            dirs.push(PathBuf::from(dir));
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            dirs.push(dir.join(resources_blood_dir(platform)));
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        dirs.push(cwd.join(resources_blood_dir(platform)));
        dirs.push(cwd.join("target").join("blood-tools").join(platform));
    }
    if let Some(root) = repo_root() {
        dirs.push(root.join(resources_blood_dir(platform)));
        dirs.push(root.join("target").join("blood-tools").join(platform));
    }
    dirs
}

/// Calcula SHA-256 de un archivo (hex en minúsculas) leyendo por bloques.
pub fn sha256_file(path: &Path) -> Option<String> {
    use std::io::Read;
    let mut file = std::fs::File::open(path).ok()?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).ok()?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Some(format!("{:x}", hasher.finalize()))
}

/// Evalúa un manifiesto contra unos directorios de búsqueda dados.
pub fn doctor_from_manifest(
    manifest: &LockManifest,
    platform: &str,
    search_dirs: &[PathBuf],
) -> DoctorReport {
    let mut binaries = Vec::new();
    if let Some(target) = manifest.targets.get(platform) {
        for (name, entry) in &target.binaries {
            let found = search_dirs
                .iter()
                .map(|dir| dir.join(&entry.file))
                .find(|candidate| candidate.is_file());
            let (state, path, hash_ok, detail) = match found {
                None => (
                    BinaryState::Missing,
                    None,
                    None,
                    format!("no encontrado en {} directorios", search_dirs.len()),
                ),
                Some(path) => {
                    let expected = entry.sha256.trim();
                    if expected.is_empty() {
                        (
                            BinaryState::Ready,
                            Some(path.display().to_string()),
                            None,
                            "presente (sin hash en el manifiesto)".to_string(),
                        )
                    } else {
                        let actual = sha256_file(&path);
                        let ok = actual
                            .as_deref()
                            .map(|hash| hash.eq_ignore_ascii_case(expected))
                            .unwrap_or(false);
                        if ok {
                            (
                                BinaryState::Ready,
                                Some(path.display().to_string()),
                                Some(true),
                                "hash verificado".to_string(),
                            )
                        } else {
                            (
                                BinaryState::HashMismatch,
                                Some(path.display().to_string()),
                                Some(false),
                                "SHA-256 no coincide con el manifiesto".to_string(),
                            )
                        }
                    }
                }
            };
            binaries.push(BinaryReport {
                name: name.clone(),
                file: entry.file.clone(),
                version: entry.version.clone(),
                source: entry.source.clone(),
                required: entry.required,
                shim: entry.shim.clone(),
                state,
                path,
                hash_ok,
                detail,
            });
        }
    }
    DoctorReport {
        platform: platform.to_string(),
        manifest_path: None,
        blood_toolchain: manifest.blood_toolchain.clone(),
        binaries,
    }
}

/// Ejecuta el doctor resolviendo manifiesto y directorios desde el entorno.
pub fn doctor(platform: &str) -> DoctorReport {
    let manifest_path = find_manifest();
    let manifest = match &manifest_path {
        Some(path) => LockManifest::load(path).ok(),
        None => None,
    };
    match manifest {
        Some(manifest) => {
            let mut report =
                doctor_from_manifest(&manifest, platform, &binary_search_dirs(platform));
            report.manifest_path = manifest_path.map(|p| p.display().to_string());
            report
        }
        None => DoctorReport {
            platform: platform.to_string(),
            manifest_path: None,
            blood_toolchain: "desconocida".to_string(),
            binaries: Vec::new(),
        },
    }
}

/// Catálogo con la disponibilidad real de cada herramienta.
pub fn catalog_status() -> Vec<ToolDescriptor> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let blood_ready = blood::find_blood_binary(&cwd).is_some();
    catalog()
        .into_iter()
        .map(|mut tool| {
            let canonical = canonical_tool_name(tool.name);
            tool.available = match canonical {
                "grep" => is_available("bgrep", &["rg"]),
                "glob" => is_available("bfd", &["fd"]),
                "json_query" => is_available("bjq", &["jq"]),
                "disk_usage" => is_available("bdu", &[]),
                "code_stats" => is_available("blood-loc", &[]),
                "diff" => true,
                "csv_query" => is_available("bcsv", &[]),
                "toml_query" => is_available("btoml", &[]),
                "shell" | "read" | "write" | "edit" | "list_dir" | "process" => true,
                "blood_run" | "blood_test" => blood_ready,
                _ => false,
            };
            tool
        })
        .collect()
}

/// Runtime de herramientas para un workspace concreto.
#[derive(Debug, Clone)]
pub struct ToolRuntime {
    pub root: PathBuf,
    pub config: ToolsConfig,
    pub shims_dir: PathBuf,
}

impl ToolRuntime {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            config: ToolsConfig::default(),
            shims_dir: crate::Paths::from_env().shims_dir(),
        }
    }

    pub fn with_config(mut self, config: ToolsConfig) -> Self {
        self.config = config;
        self
    }

    pub fn with_shims_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.shims_dir = dir.into();
        self
    }

    /// Ejecuta una herramienta por nombre con argumentos JSON.
    pub fn execute(
        &self,
        name: &str,
        arguments: &serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        self.execute_with_output(name, arguments, &mut |_, _| {})
    }

    /// Ejecuta una herramienta reenviando la salida incremental (stdout/stderr)
    /// al callback `on_output(is_stderr, texto)`.
    pub fn execute_with_output(
        &self,
        name: &str,
        arguments: &serde_json::Value,
        on_output: &mut dyn FnMut(bool, &str),
    ) -> Result<ToolOutput, ToolError> {
        let root = std::fs::canonicalize(&self.root).unwrap_or_else(|_| self.root.clone());
        let canonical = canonical_tool_name(name);
        match canonical {
            "grep" => adapters::grep(&root, arguments),
            "glob" => adapters::glob(&root, arguments),
            "json_query" => adapters::json_query(&root, arguments),
            "disk_usage" => adapters::disk_usage(&root, arguments),
            "code_stats" => adapters::code_stats(&root, arguments),
            "diff" => adapters::file_diff(&root, arguments),
            "csv_query" => adapters::csv_query(&root, arguments),
            "toml_query" => adapters::toml_query(&root, arguments),
            "shell" => self.shell(&root, arguments, on_output),
            "read" => fs::read(&root, arguments),
            "write" => fs::write(&root, arguments),
            "edit" => fs::edit(&root, arguments),
            "list_dir" => fs::list_dir(&root, arguments),
            "process" => self.process_tool(arguments),
            "blood_run" => blood::blood_run(&root, arguments),
            "blood_test" => blood::blood_test(&root, arguments),
            other => Err(ToolError::new(
                ToolErrorCode::InvalidArgs,
                format!("herramienta desconocida: {other}"),
            )),
        }
    }

    /// Comprueba permisos (solo Allow automático) y ejecuta.
    pub fn execute_with_policy(
        &self,
        name: &str,
        arguments: &serde_json::Value,
        policy: &PermissionPolicy,
    ) -> Result<ToolOutput, ToolError> {
        let target = arguments
            .get("path")
            .or_else(|| arguments.get("file"))
            .or_else(|| arguments.get("cwd"))
            .and_then(|value| value.as_str())
            .unwrap_or(".");
        let decision = policy.decide(&PermissionRequest::new(name, target));
        if decision.decision != Decision::Allow {
            return Err(ToolError::new(
                ToolErrorCode::NotAllowed,
                format!(
                    "requiere permiso ({}): {}",
                    decision.origin, decision.reason
                ),
            ));
        }
        self.execute(name, arguments)
    }

    fn process_tool(&self, arguments: &serde_json::Value) -> Result<ToolOutput, ToolError> {
        let action = arg_str(arguments, "action")
            .unwrap_or_else(|| "list".to_string())
            .trim()
            .to_ascii_lowercase();
        let info_json = |info: &process::BackgroundInfo| {
            serde_json::json!({
                "id": info.id,
                "command": info.command,
                "running": info.running,
                "exit_code": info.exit_code,
                "elapsed_ms": info.elapsed_ms,
                "truncated": info.truncated,
                "stdout": info.stdout,
                "stderr": info.stderr,
            })
        };
        match action.as_str() {
            "list" => {
                let items = process::background_list();
                let text = if items.is_empty() {
                    "(sin procesos en segundo plano)".to_string()
                } else {
                    items
                        .iter()
                        .map(|info| {
                            format!(
                                "{} · {} · {} ms · {}",
                                info.id,
                                if info.running {
                                    "en ejecución".to_string()
                                } else {
                                    format!("terminado ({:?})", info.exit_code)
                                },
                                info.elapsed_ms,
                                info.command.lines().next().unwrap_or("")
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                };
                Ok(ToolOutput {
                    content: vec![ContentBlock::Text { text: text.clone() }],
                    is_error: false,
                    metadata: ToolMeta {
                        backend: "rust:process".to_string(),
                        truncated: false,
                        bytes_out: text.len() as u64,
                        duration_ms: 0,
                        extra: serde_json::json!({
                            "processes": items.iter().map(info_json).collect::<Vec<_>>()
                        }),
                    },
                })
            }
            "output" | "status" | "poll" => {
                let id = arg_str(arguments, "id")
                    .ok_or_else(|| ToolError::new(ToolErrorCode::InvalidArgs, "falta 'id'"))?;
                let info = process::background_info(&id).ok_or_else(|| {
                    ToolError::new(
                        ToolErrorCode::NotFound,
                        format!("no existe el proceso '{id}'"),
                    )
                })?;
                let mut text = format!(
                    "{} · {} · {} ms\n",
                    info.id,
                    if info.running {
                        "en ejecución".to_string()
                    } else {
                        format!("terminado ({:?})", info.exit_code)
                    },
                    info.elapsed_ms
                );
                if !info.stdout.trim_end().is_empty() {
                    text.push_str("[stdout]\n");
                    text.push_str(info.stdout.trim_end());
                    text.push('\n');
                }
                if !info.stderr.trim_end().is_empty() {
                    text.push_str("[stderr]\n");
                    text.push_str(info.stderr.trim_end());
                    text.push('\n');
                }
                let (text, truncated) = truncate_text(&text, self.config.max_output_bytes);
                Ok(ToolOutput {
                    content: vec![ContentBlock::Text { text: text.clone() }],
                    is_error: false,
                    metadata: ToolMeta {
                        backend: "rust:process".to_string(),
                        truncated: truncated || info.truncated,
                        bytes_out: text.len() as u64,
                        duration_ms: 0,
                        extra: info_json(&info),
                    },
                })
            }
            "kill" | "stop" | "terminate" => {
                let id = arg_str(arguments, "id")
                    .ok_or_else(|| ToolError::new(ToolErrorCode::InvalidArgs, "falta 'id'"))?;
                let killed = process::background_kill(&id)
                    .map_err(|message| ToolError::new(ToolErrorCode::NotFound, message))?;
                let text = if killed {
                    format!("proceso {id} terminado")
                } else {
                    format!("el proceso {id} ya había terminado")
                };
                Ok(ToolOutput {
                    content: vec![ContentBlock::Text { text: text.clone() }],
                    is_error: false,
                    metadata: ToolMeta {
                        backend: "rust:process".to_string(),
                        truncated: false,
                        bytes_out: text.len() as u64,
                        duration_ms: 0,
                        extra: serde_json::json!({"id": id, "killed": killed}),
                    },
                })
            }
            other => Err(ToolError::new(
                ToolErrorCode::InvalidArgs,
                format!("acción de process desconocida: {other} (usa list, output o kill)"),
            )),
        }
    }

    fn shell(
        &self,
        root: &Path,
        arguments: &serde_json::Value,
        on_output: &mut dyn FnMut(bool, &str),
    ) -> Result<ToolOutput, ToolError> {
        let command = arg_str(arguments, "command")
            .filter(|text| !text.trim().is_empty())
            .ok_or_else(|| ToolError::new(ToolErrorCode::InvalidArgs, "falta 'command'"))?;
        if command.len() > 16_000 {
            return Err(ToolError::new(
                ToolErrorCode::TooLarge,
                "'command' supera 16 000 chars",
            ));
        }
        let cwd = match arg_str(arguments, "cwd") {
            Some(raw) => fs::validate_path(root, &raw, true)?,
            None => root.to_path_buf(),
        };
        let extra_env = shell::parse_env(arguments.get("env"));
        let created = shims::create_shims(&self.shims_dir, &self.config.shims)?;
        if arg_bool(arguments, "background").unwrap_or(false) {
            let id = shell::start_shell_background(&command, &cwd, &self.shims_dir, &extra_env)?;
            let text = format!(
                "Proceso en segundo plano iniciado: {id}. Consulta su salida con process {{\"action\":\"output\",\"id\":\"{id}\"}} o termínalo con kill."
            );
            return Ok(ToolOutput {
                content: vec![ContentBlock::Text { text: text.clone() }],
                is_error: false,
                metadata: ToolMeta {
                    backend: "rust:shell:background".to_string(),
                    truncated: false,
                    bytes_out: text.len() as u64,
                    duration_ms: 0,
                    extra: serde_json::json!({
                        "background_id": id,
                        "command": command,
                        "shims": created
                    }),
                },
            });
        }
        let timeout_ms = arg_u64(arguments, "timeout_ms")
            .unwrap_or(120_000)
            .clamp(1_000, 600_000);
        let started = std::time::Instant::now();
        let output = shell::run_shell_streaming(
            &command,
            &cwd,
            &self.shims_dir,
            timeout_ms,
            &extra_env,
            on_output,
        )?;
        if output.timed_out {
            return Err(ToolError::new(
                ToolErrorCode::Timeout,
                format!("el comando superó el tiempo límite de {timeout_ms} ms"),
            ));
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let mut text = String::new();
        if !stdout.trim_end().is_empty() {
            text.push_str(stdout.trim_end());
        }
        if !stderr.trim_end().is_empty() {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str("[stderr]\n");
            text.push_str(stderr.trim_end());
        }
        if text.is_empty() {
            text.push_str("(sin salida)");
        }
        let (text, truncated) = truncate_text(&text, self.config.max_output_bytes);
        let code = output.code.unwrap_or(-1);
        Ok(ToolOutput {
            content: vec![ContentBlock::Text { text: text.clone() }],
            is_error: code != 0,
            metadata: ToolMeta {
                backend: "rust:shell".to_string(),
                truncated: truncated || output.truncated,
                bytes_out: text.len() as u64,
                duration_ms: started.elapsed().as_millis() as u64,
                extra: serde_json::json!({ "exit_code": code, "shims": created }),
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kitsune-v2-tools-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    const SAMPLE: &str = r#"{
      "schema": 1,
      "blood_toolchain": "0.0.22",
      "blood_commit": "abc",
      "targets": {
        "windows-x64": {
          "triple": "x86_64-pc-windows-msvc",
          "binaries": {
            "bgrep": {
              "file": "bgrep.exe",
              "source": "build",
              "entry": "bgrep.main",
              "version": "0.0.22",
              "sha256": "",
              "compat": "rg",
              "required": true,
              "shim": "rg"
            }
          }
        }
      }
    }"#;

    #[test]
    fn parsea_manifiesto_y_resuelve_presente_ausente() {
        let manifest: LockManifest = serde_json::from_str(SAMPLE).unwrap();
        assert_eq!(manifest.schema, 1);
        let dir = temp_dir("manifest");
        let missing = doctor_from_manifest(&manifest, "windows-x64", std::slice::from_ref(&dir));
        assert_eq!(missing.binaries[0].state, BinaryState::Missing);

        let bin_dir = dir.join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::write(bin_dir.join("bgrep.exe"), b"fake").unwrap();
        let present = doctor_from_manifest(&manifest, "windows-x64", &[bin_dir]);
        assert_eq!(present.binaries[0].state, BinaryState::Ready);
        assert_eq!(present.binaries[0].hash_ok, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn detecta_hash_incorrecto() {
        let dir = temp_dir("hash");
        let file = dir.join("bgrep.exe");
        std::fs::write(&file, b"fake").unwrap();
        let mut manifest: LockManifest = serde_json::from_str(SAMPLE).unwrap();
        manifest
            .targets
            .get_mut("windows-x64")
            .unwrap()
            .binaries
            .get_mut("bgrep")
            .unwrap()
            .sha256 = "00".repeat(32);
        let report = doctor_from_manifest(&manifest, "windows-x64", std::slice::from_ref(&dir));
        assert_eq!(report.binaries[0].state, BinaryState::HashMismatch);
        assert_eq!(report.binaries[0].hash_ok, Some(false));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn catalogo_con_descripciones_cortas() {
        let tools = catalog();
        assert!(tools.len() >= 9);
        for tool in tools {
            assert!(
                tool.description.chars().count() <= 150,
                "descripción demasiado larga para {}",
                tool.name
            );
        }
    }

    #[test]
    fn configuracion_por_defecto() {
        let cfg = ToolsConfig::default();
        assert_eq!(cfg.backend, ToolBackend::Auto);
        assert_eq!(cfg.shims, vec!["rg", "fd", "du"]);
        assert_eq!(cfg.max_output_bytes, 65_536);
    }

    #[test]
    fn clave_de_plataforma_conocida() {
        assert!(matches!(
            platform_key(),
            "windows-x64" | "linux-x64" | "macos-arm64"
        ));
    }

    #[test]
    fn alias_dsh_y_herramientas_nuevas() {
        assert_eq!(canonical_tool_name("read_file"), "read");
        assert_eq!(canonical_tool_name("write_file"), "write");
        assert_eq!(canonical_tool_name("edit_file"), "edit");
        assert_eq!(canonical_tool_name("grep_search"), "grep");
        assert_eq!(canonical_tool_name("exec_shell"), "shell");
        assert_eq!(canonical_tool_name("list_dir"), "list_dir");
        let names: Vec<&str> = catalog().into_iter().map(|tool| tool.name).collect();
        for expected in [
            "read_file",
            "write_file",
            "edit_file",
            "grep_search",
            "exec_shell",
            "list_dir",
            "process",
            "blood_run",
            "blood_test",
        ] {
            assert!(names.contains(&expected), "falta {expected} en el catálogo");
        }
        let dir = temp_dir("alias");
        std::fs::write(dir.join("nota.txt"), "hola alias\n").unwrap();
        let runtime = ToolRuntime::new(&dir);
        let read_out = runtime
            .execute("read_file", &serde_json::json!({"path": "nota.txt"}))
            .unwrap();
        assert!(read_out.plain_text().contains("hola alias"));
        runtime
            .execute(
                "edit_file",
                &serde_json::json!({"path": "nota.txt", "old": "hola", "new": "saludos"}),
            )
            .unwrap();
        let list_out = runtime
            .execute("list_dir", &serde_json::json!({"path": "."}))
            .unwrap();
        assert!(list_out.plain_text().contains("nota.txt"));
        let process_out = runtime
            .execute("process", &serde_json::json!({"action": "list"}))
            .unwrap();
        assert!(!process_out.is_error);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
