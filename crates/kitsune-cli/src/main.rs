//! CLI y REPL de Kitsune: motor real con herramientas, permisos
//! interactivos, memoria SQLite, POD, aprendizaje, MCP/LSP y utilidades Blood.

use std::io::{self, BufRead, Write};
use std::path::Path;

use clap::{Parser, Subcommand};
use kitsune_core::advisor;
use kitsune_core::agent::{
    run_turn_with, ApprovalDecision, ApprovalRequest, TurnConfig, TurnOutcome,
};
use kitsune_core::checkpoint;
use kitsune_core::commands;
use kitsune_core::external::ExternalTools;
use kitsune_core::learning::{self, DEFAULT_MEMORY_BUDGET};
use kitsune_core::llm::{AgentProvider, ToolChatProvider};
use kitsune_core::memory::Store;
use kitsune_core::modes::AgentMode;
use kitsune_core::permissions::{self, PermissionPolicy};
use kitsune_core::tools::{self, extras, BinaryState, ToolDescriptor, ToolRuntime};
use kitsune_core::{AgentEvent, Engine, Paths, TodoStatus, APP_NAME};

#[derive(Parser, Debug)]
#[command(
    name = "kitsune",
    version,
    about = "Kitsune — tu agente de código en Rust",
    long_about = None
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
enum McpAction {
    /// Lista servidores configurados y descubre sus herramientas
    List {
        /// Salida en JSON
        #[arg(long)]
        json: bool,
    },
    /// Invoca una herramienta de un servidor MCP configurado
    Call {
        /// Nombre del servidor en .kitsune/mcp.json
        server: String,
        /// Nombre de la herramienta
        tool: String,
        /// Argumentos JSON
        #[arg(default_value = "{}")]
        args: String,
    },
}

#[derive(Subcommand, Debug)]
enum SessionAction {
    /// Lista las sesiones guardadas
    List {
        /// Salida en JSON
        #[arg(long)]
        json: bool,
    },
    /// Borra una sesión y sus mensajes
    Delete { id: String },
    /// Renombra una sesión
    Rename { id: String, title: String },
    /// Duplica una sesión (mensajes y plan) con un id nuevo
    Fork {
        id: String,
        /// Título de la copia
        #[arg(long)]
        title: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Muestra el estado de los binarios Blood y del manifiesto
    Doctor {
        /// Salida en JSON
        #[arg(long)]
        json: bool,
    },
    /// Lista el catálogo de herramientas del agente
    Tools {
        /// Salida en JSON
        #[arg(long)]
        json: bool,
    },
    /// Inicia el REPL (agente real si hay claves; si no, eco local)
    Repl {
        /// Modo inicial: plan o code
        #[arg(long, default_value = "code")]
        mode: String,
    },
    /// Lista, borra, renombra o bifurca sesiones guardadas en SQLite
    Sessions {
        #[command(subcommand)]
        action: Option<SessionAction>,
    },
    /// Lista o deshace checkpoints de escritura (undo)
    Undo {
        /// Lista los checkpoints sin deshacer nada
        #[arg(long)]
        list: bool,
        /// Deshace un checkpoint concreto por id (por defecto el último)
        #[arg(long)]
        id: Option<u64>,
        /// Directorio de trabajo (por defecto el actual)
        #[arg(long)]
        workspace: Option<String>,
    },
    /// Lista comandos personalizados (`.kitsune/commands/*.md` y globales)
    #[command(name = "commands")]
    ListCustom {
        /// Salida en JSON
        #[arg(long)]
        json: bool,
    },
    /// Muestra la memoria curada guardada en SQLite
    Memory,
    /// Añade un recuerdo a la memoria curada
    MemoryAdd {
        /// Texto del recuerdo
        text: String,
        /// Ámbito: proyecto o global
        #[arg(default_value = "proyecto")]
        scope: String,
    },
    /// Edita el texto de un recuerdo por id
    MemoryEdit {
        /// Id del recuerdo
        id: i64,
        /// Nuevo texto
        text: String,
    },
    /// Olvida un recuerdo por id
    MemoryForget { id: i64 },
    /// Ejecuta una herramienta de Kitsune sobre el directorio actual (JSON)
    Tool {
        /// Nombre: grep, glob, json_query, disk_usage, code_stats, diff, csv_query, toml_query, shell, read, write, edit
        name: String,
        /// Argumentos en JSON
        #[arg(default_value = "{}")]
        args: String,
    },
    /// Lista las skills del proyecto (`.kitsune/skills/*.md`) y su catálogo
    Skills,
    /// Muestra el estado de aprendizaje (memoria, skills, reglas) o cura con --apply
    Learn {
        /// Ejecuta consolidación de memoria y archivo de skills obsoletas
        #[arg(long)]
        apply: bool,
        /// Presupuesto máximo de recuerdos
        #[arg(long, default_value_t = DEFAULT_MEMORY_BUDGET)]
        budget: usize,
        /// Días sin tocar para archivar una skill (0 = no archivar)
        #[arg(long, default_value_t = 30)]
        max_age_days: u64,
    },
    /// Genera el plan POD de un objetivo sobre el proyecto actual
    Pod {
        /// Objetivo del turno
        objective: String,
        /// Archivos que se prevén tocar (eleva el nivel)
        #[arg(long, default_value_t = 0)]
        touched: usize,
        /// El objetivo toca rutas sensibles
        #[arg(long)]
        sensitive: bool,
        /// Ejecuta la escalera de checks y registra la ejecución en SQLite
        #[arg(long)]
        run: bool,
    },
    /// Ejecuta un turno del agente con herramientas (requiere OPENAI_API_KEY o NVIDIA_API_KEY)
    Agent {
        /// Petición para el agente (puede ser `/comando args` si existe el comando)
        prompt: String,
        /// Permite todas las herramientas sin preguntar (las salvaguardas siguen pidiendo confirmación)
        #[arg(long)]
        full_access: bool,
        /// Modo de operación: plan (solo lectura) o code (con aprobaciones)
        #[arg(long, default_value = "code")]
        mode: String,
        /// Emite los eventos del turno como JSON Lines (stdout)
        #[arg(long)]
        json: bool,
        /// Reanuda o crea una sesión con este id
        #[arg(long)]
        session: Option<String>,
        /// Directorio de trabajo (por defecto el actual)
        #[arg(long)]
        workspace: Option<String>,
    },
    /// Muestra el diff unificado entre dos archivos del workspace
    Diff {
        /// Archivo original
        old: String,
        /// Archivo nuevo
        new: String,
    },
    /// Genera un handoff determinista de una sesión en .kitsune/handoffs
    Handoff {
        /// Id de la sesión (por defecto la más reciente)
        #[arg(long)]
        session: Option<String>,
        /// Directorio de trabajo (por defecto el actual)
        #[arg(long)]
        workspace: Option<String>,
    },
    /// Exporta una sesión a Markdown/HTML (con bmd si está disponible)
    Export {
        /// Id de la sesión
        session: String,
        /// Salida ANSI para terminal en vez de HTML
        #[arg(long)]
        ansi: bool,
        /// Archivo de salida (por defecto stdout)
        #[arg(short, long)]
        output: Option<String>,
    },
    /// Vista previa de un archivo con bbat (o fallback Rust)
    Preview {
        /// Archivo del workspace
        file: String,
        /// Rango de líneas N:M (1-based)
        #[arg(long)]
        range: Option<String>,
    },
    /// Lista o invoca servidores MCP configurados en .kitsune/mcp.json
    Mcp {
        #[command(subcommand)]
        action: Option<McpAction>,
    },
    /// Lista servidores LSP configurados en .kitsune/lsp.json y su handshake
    Lsp {
        /// Salida en JSON
        #[arg(long)]
        json: bool,
    },
}

fn main() {
    // Compatibilidad OpenCode: importa credenciales de OpenCode (Zen/Go) desde
    // `auth.json` u `opencode.json[c]` si aún no hay clave guardada.
    let _ = kitsune_core::providers::import_opencode_credentials_at(&Paths::from_env());
    let cli = Cli::parse();
    match cli.command {
        None => {
            println!("{APP_NAME} {}", kitsune_core::VERSION);
            println!("Usa `kitsune repl` para conversar o `kitsune --help` para ver comandos.");
        }
        Some(Commands::Doctor { json }) => run_doctor(json),
        Some(Commands::Tools { json }) => run_tools(json),
        Some(Commands::Repl { mode }) => run_repl(&mode),
        Some(Commands::Sessions { action }) => run_sessions(action),
        Some(Commands::Undo {
            list,
            id,
            workspace,
        }) => run_undo(list, id, workspace.as_deref()),
        Some(Commands::ListCustom { json }) => run_commands(json),
        Some(Commands::Memory) => run_memory(),
        Some(Commands::MemoryAdd { text, scope }) => {
            let paths = Paths::from_env();
            let result = Store::open(&paths.db_path()).and_then(|store| {
                let (id, created) = store.add_or_update_memory(&scope, &text)?;
                let curated = learning::auto_curate_memory(&store)?;
                Ok((id, created, curated))
            });
            match result {
                Ok((id, created, curated)) => {
                    if created {
                        println!("Recuerdo guardado con id {id} ({scope}).");
                    } else {
                        println!(
                            "Recuerdo equivalente ya existente con id {id} ({scope}); actualizado."
                        );
                    }
                    if let Some(report) = curated {
                        println!(
                            "Curaduría automática: memoria {}→{} (duplicados {}, recortados {}).",
                            report.before,
                            report.after,
                            report.removed_duplicates,
                            report.removed_over_budget
                        );
                    }
                }
                Err(error) => eprintln!("No se pudo guardar el recuerdo: {error}"),
            }
        }
        Some(Commands::MemoryEdit { id, text }) => {
            let paths = Paths::from_env();
            match Store::open(&paths.db_path()).and_then(|store| store.update_memory(id, &text)) {
                Ok(true) => println!("Recuerdo {id} actualizado."),
                Ok(false) => eprintln!("No existe el recuerdo {id}."),
                Err(error) => eprintln!("No se pudo editar: {error}"),
            }
        }
        Some(Commands::MemoryForget { id }) => {
            let paths = Paths::from_env();
            match Store::open(&paths.db_path()).and_then(|store| store.forget_memory(id)) {
                Ok(true) => println!("Recuerdo {id} olvidado."),
                Ok(false) => eprintln!("No existe el recuerdo {id}."),
                Err(error) => eprintln!("No se pudo olvidar: {error}"),
            }
        }
        Some(Commands::Tool { name, args }) => run_tool(&name, &args),
        Some(Commands::Agent {
            prompt,
            full_access,
            mode,
            json,
            session,
            workspace,
        }) => run_agent(
            &prompt,
            full_access,
            workspace.as_deref(),
            &mode,
            json,
            session.as_deref(),
        ),
        Some(Commands::Skills) => {
            let root = current_root();
            let skills = kitsune_core::skills::load_skills(&root);
            if skills.is_empty() {
                println!("Sin skills en .kitsune/skills/*.md");
            } else {
                println!("{}", kitsune_core::skills::catalog_prompt(&skills));
            }
        }
        Some(Commands::Learn {
            apply,
            budget,
            max_age_days,
        }) => run_learn(apply, budget, max_age_days),
        Some(Commands::Pod {
            objective,
            touched,
            sensitive,
            run,
        }) => run_pod(&objective, touched, sensitive, run),
        Some(Commands::Handoff { session, workspace }) => {
            run_handoff(session.as_deref(), workspace.as_deref())
        }
        Some(Commands::Diff { old, new }) => run_diff(&old, &new),
        Some(Commands::Export {
            session,
            ansi,
            output,
        }) => run_export(&session, ansi, output.as_deref()),
        Some(Commands::Preview { file, range }) => run_preview(&file, range.as_deref()),
        Some(Commands::Mcp { action }) => run_mcp(action),
        Some(Commands::Lsp { json }) => run_lsp(json),
    }
}

fn current_root() -> std::path::PathBuf {
    std::env::current_dir().unwrap_or_else(|_| ".".into())
}

/// Estado efectivo del ciclo POD: ajuste persistido (`providers.json`) con
/// override de entorno `KITSUNE_POD` (0/false/off lo apaga).
fn pod_enabled_now() -> bool {
    let store = kitsune_core::providers::ProvidersStore::load(&Paths::from_env());
    kitsune_core::pod::resolve_enabled(store.pod_enabled)
}

/// Comportamiento efectivo del agente: ajuste guardado con override de
/// entorno `KITSUNE_AGENT_BEHAVIOR`.
fn agent_behavior_now() -> kitsune_core::harness::AgentBehavior {
    let store = kitsune_core::providers::ProvidersStore::load(&Paths::from_env());
    store.agent_behavior.resolve()
}

/// Contexto del proyecto (advisor): POD, memoria curada, skills y reglas.
fn project_context(
    root: &Path,
    objective: &str,
    store: Option<&Store>,
    pod_enabled: bool,
) -> String {
    advisor::compose_context(
        root,
        objective,
        store,
        advisor::DEFAULT_ADVISOR_BUDGET_CHARS,
        pod_enabled,
    )
}

fn read_line_stdin() -> Option<String> {
    let mut line = String::new();
    match io::stdin().lock().read_line(&mut line) {
        Ok(0) | Err(_) => None,
        Ok(_) => Some(line.trim().to_string()),
    }
}

fn approval_from_answer(answer: &str) -> ApprovalDecision {
    match answer.trim().to_lowercase().as_str() {
        "s" | "si" | "sí" | "y" => ApprovalDecision::AllowOnce,
        "t" | "todo" | "sesion" | "sesión" => ApprovalDecision::AllowSession,
        "p" | "proyecto" | "project" => ApprovalDecision::AllowProject,
        _ => ApprovalDecision::Deny,
    }
}

fn prompt_approval(request: &ApprovalRequest) -> ApprovalDecision {
    println!();
    println!(
        "[aprobación] {} → {} ({})",
        request.tool, request.target, request.risk
    );
    println!("  motivo: {} [{}]", request.reason, request.origin);
    print!("¿Permitir? [s]í una vez / [t]oda la sesión / [p]royecto / [n]o: ");
    let _ = io::stdout().flush();
    let answer = read_line_stdin().unwrap_or_default();
    approval_from_answer(&answer)
}

fn prompt_approval_json(request: &ApprovalRequest) -> ApprovalDecision {
    eprintln!();
    eprintln!(
        "[aprobación] {} → {} ({})",
        request.tool, request.target, request.risk
    );
    eprintln!("  motivo: {} [{}]", request.reason, request.origin);
    eprint!("¿Permitir? [s]í una vez / [t]oda la sesión / [p]royecto / [n]o: ");
    let _ = io::stderr().flush();
    let answer = read_line_stdin().unwrap_or_default();
    approval_from_answer(&answer)
}

fn prompt_question(_id: &str, prompt: &str) -> String {
    println!();
    println!("[pregunta del agente] {prompt}");
    print!("respuesta> ");
    let _ = io::stdout().flush();
    read_line_stdin().unwrap_or_else(|| "(sin respuesta)".to_string())
}

fn prompt_question_json(_id: &str, prompt: &str) -> String {
    eprintln!();
    eprintln!("[pregunta del agente] {prompt}");
    eprint!("respuesta> ");
    let _ = io::stderr().flush();
    read_line_stdin().unwrap_or_else(|| "(sin respuesta)".to_string())
}

/// Opciones de ejecución de un turno desde la CLI/REPL.
struct AgentRunOptions<'a> {
    mode: AgentMode,
    store: Option<&'a Store>,
    session_id: &'a str,
    checkpoint_log: Option<&'a Path>,
    json: bool,
}

/// Ejecuta un turno de agente con eventos impresos en la terminal (o JSON
/// Lines con `--json`) y aprobaciones interactivas por stdin.
fn run_agent_turn<P: ToolChatProvider>(
    provider: &P,
    runtime: &ToolRuntime,
    policy: &PermissionPolicy,
    history: &mut Vec<serde_json::Value>,
    prompt: &str,
    extra_context: &str,
    options: &AgentRunOptions<'_>,
) -> Result<TurnOutcome, String> {
    let json = options.json;
    let mut line_start = true;
    let mut in_reasoning = false;
    let mut on_event = |event: AgentEvent| {
        if json {
            println!(
                "{}",
                serde_json::to_string(&event).unwrap_or_else(|_| "{}".to_string())
            );
            return;
        }
        match event {
            AgentEvent::TextDelta { delta, .. } => {
                if in_reasoning {
                    println!();
                    in_reasoning = false;
                }
                print!("{delta}");
                let _ = io::stdout().flush();
                line_start = delta.ends_with('\n');
            }
            AgentEvent::ReasoningDelta { delta, .. } => {
                // La salida de texto y razonamiento comparten el mismo flujo.
                if !in_reasoning {
                    if !line_start {
                        println!();
                    }
                    print!("[razón] ");
                    in_reasoning = true;
                }
                print!("{delta}");
                let _ = io::stdout().flush();
                line_start = delta.ends_with('\n');
            }
            AgentEvent::ToolOutputDelta { .. } => {
                // La salida en vivo se muestra en la GUI; la CLI imprime el
                // resultado consolidado en ToolResult.
            }
            AgentEvent::ToolCallRequested {
                name, arguments, ..
            } => {
                if in_reasoning {
                    println!();
                    in_reasoning = false;
                }
                if !line_start {
                    println!();
                }
                let brief: String = arguments.to_string().chars().take(160).collect();
                println!("· {name} {brief}");
                line_start = true;
            }
            AgentEvent::ToolResult { output, .. } => {
                let text = output.plain_text();
                let first: String = text
                    .lines()
                    .next()
                    .unwrap_or("")
                    .chars()
                    .take(160)
                    .collect();
                let state = if output.is_error { "error" } else { "ok" };
                println!("  ↳ [{state}] {} — {first}", output.metadata.backend);
                line_start = true;
            }
            AgentEvent::TodoUpdated { items, .. } => {
                if !line_start {
                    println!();
                }
                println!("[plan] {}", kitsune_core::summarize_todos(&items));
                for item in &items {
                    let mark = match item.status {
                        TodoStatus::Pending => "[ ]",
                        TodoStatus::InProgress => "[~]",
                        TodoStatus::Completed => "[x]",
                    };
                    println!("  {mark} {} ({})", item.content, item.priority);
                }
                line_start = true;
            }
            AgentEvent::SubagentStarted {
                prompt,
                role,
                model,
                ..
            } => {
                if !line_start {
                    println!();
                }
                let brief: String = prompt
                    .lines()
                    .next()
                    .unwrap_or("")
                    .chars()
                    .take(120)
                    .collect();
                println!("[subagente:{role} · {model}] {brief}");
                line_start = true;
            }
            AgentEvent::SubagentFinished {
                summary, is_error, ..
            } => {
                let state = if is_error { "error" } else { "ok" };
                let first: String = summary
                    .lines()
                    .next()
                    .unwrap_or("")
                    .chars()
                    .take(160)
                    .collect();
                println!("  [subagente {state}] {first}");
                line_start = true;
            }
            AgentEvent::StepLimitReached { iterations, .. } => {
                if !line_start {
                    println!();
                }
                println!(
                    "[límite] Se alcanzó el máximo de {iterations} iteraciones; el agente cerró con un resumen."
                );
                line_start = true;
            }
            AgentEvent::UserMessageInjected { text, .. } => {
                if !line_start {
                    println!();
                }
                println!("[usuario en vivo] {text}");
                line_start = true;
            }
            AgentEvent::ContextCompacted {
                removed_messages,
                removed_tool_calls,
                tokens_before,
                tokens_after,
                ..
            } => {
                if !line_start {
                    println!();
                }
                println!(
                    "[contexto] autocompactado: {tokens_before} → {tokens_after} tokens ({removed_messages} mensajes, {removed_tool_calls} tool calls omitidos)"
                );
                line_start = true;
            }
            AgentEvent::Error { message, .. } => {
                if !line_start {
                    println!();
                }
                eprintln!("[error] {message}");
                line_start = true;
            }
            _ => {}
        }
    };
    let mut approve = |request: &ApprovalRequest| {
        if json {
            prompt_approval_json(request)
        } else {
            prompt_approval(request)
        }
    };
    let mut answer = |id: &str, prompt: &str| {
        if json {
            prompt_question_json(id, prompt)
        } else {
            prompt_question(id, prompt)
        }
    };
    let mut external = ExternalTools::from_root(&runtime.root);
    let mut config = TurnConfig::new(&mut on_event, &mut approve);
    config.extra_context = extra_context;
    config.mode = options.mode;
    config.session_id = options.session_id;
    config.store = options.store;
    config.checkpoint_log = options.checkpoint_log;
    config.answer = Some(&mut answer);
    config.external = Some(&mut external);
    config.verify_gate = true;
    config.pod_enabled = pod_enabled_now();
    config.agent_behavior = agent_behavior_now();
    let result = run_turn_with(provider, runtime, policy, history, prompt, &mut config);
    if !json && !line_start {
        println!();
    }
    if !json {
        if let Ok(outcome) = &result {
            if outcome.tool_calls > 0 || outcome.verification_nudged || outcome.guard_nudges > 0 {
                println!("[evidencia] {}", outcome.evidence.summary_line());
            }
        }
    }
    result
}

fn expand_custom_command(root: &Path, input: &str) -> String {
    let global = Paths::from_env().commands_dir();
    commands::resolve_invocation(root, Some(&global), input)
        .map(|(_, expanded)| expanded)
        .unwrap_or_else(|| input.to_string())
}

fn run_agent(
    prompt: &str,
    full_access: bool,
    workspace: Option<&str>,
    mode_raw: &str,
    json: bool,
    session_arg: Option<&str>,
) {
    let Some(mode) = AgentMode::parse(mode_raw) else {
        eprintln!("Modo inválido '{mode_raw}'. Usa plan o code.");
        std::process::exit(2);
    };
    let Some(provider) = AgentProvider::from_env() else {
        eprintln!(
            "Configura OPENAI_API_KEY (con OPENAI_BASE_URL/KITSUNE_MODEL), NVIDIA_API_KEY (NIM, OpenAI-compatible) o ANTHROPIC_API_KEY para usar `kitsune agent`."
        );
        std::process::exit(2);
    };
    let root = match workspace {
        Some(dir) => std::path::PathBuf::from(dir),
        None => current_root(),
    };
    let root = std::fs::canonicalize(&root).unwrap_or(root);
    let runtime = ToolRuntime::new(&root);
    let policy = PermissionPolicy::new(permissions::load_project_rules(&root), full_access);
    let paths = Paths::from_env();
    let store = Store::open(&paths.db_path()).ok();
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let session_id = session_arg
        .map(str::to_string)
        .unwrap_or_else(|| format!("agent-{stamp}"));
    let expanded = expand_custom_command(&root, prompt);
    if expanded != prompt && !json {
        println!("[comando] {prompt}");
    }
    let mut history = Vec::new();
    if let Some(db) = &store {
        let exists = db
            .list_sessions()
            .map(|rows| rows.iter().any(|row| row.id == session_id))
            .unwrap_or(false);
        if !exists {
            let title: String = prompt.chars().take(48).collect();
            let _ = db.create_session(&session_id, &title, provider.model());
        } else if let Ok(messages) = db.list_messages(&session_id) {
            for message in messages {
                let role = match message.role.as_str() {
                    "user" => "user",
                    "assistant" => "assistant",
                    _ => continue,
                };
                if message.content.trim().is_empty() {
                    continue;
                }
                history.push(serde_json::json!({"role": role, "content": message.content}));
            }
        }
        let _ = db.append_message(&session_id, "user", &expanded);
    }
    let context = project_context(&root, &expanded, store.as_ref(), pod_enabled_now());
    let checkpoint_log = paths.checkpoints_path();
    let options = AgentRunOptions {
        mode,
        store: store.as_ref(),
        session_id: &session_id,
        checkpoint_log: Some(&checkpoint_log),
        json,
    };
    match run_agent_turn(
        &provider,
        &runtime,
        &policy,
        &mut history,
        &expanded,
        &context,
        &options,
    ) {
        Ok(outcome) => {
            if let Some(db) = &store {
                let _ = db.append_message(&session_id, "assistant", &outcome.text);
                let _ = db.record_usage(
                    &session_id,
                    provider.name(),
                    provider.model(),
                    outcome.input_tokens,
                    outcome.output_tokens,
                    outcome.cost_usd,
                );
            }
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "type": "result",
                        "session_id": session_id,
                        "mode": mode.as_str(),
                        "text": outcome.text,
                        "tool_calls": outcome.tool_calls,
                        "iterations": outcome.iterations,
                        "input_tokens": outcome.input_tokens,
                        "output_tokens": outcome.output_tokens,
                        "cached_tokens": outcome.cached_tokens,
                        "cost_usd": outcome.cost_usd,
                        "todos": outcome.todos,
                        "evidence": outcome.evidence,
                        "verification_nudged": outcome.verification_nudged,
                        "guard_nudges": outcome.guard_nudges,
                        "compactions": outcome.compactions,
                        "tokens_compacted": outcome.tokens_compacted,
                        "pruned_messages": outcome.pruned_messages,
                        "pruned_tool_calls": outcome.pruned_tool_calls,
                        "injected_messages": outcome.injected_messages,
                        "context_budget": outcome.context_budget,
                    })
                );
            }
        }
        Err(error) => {
            eprintln!("[error] {error}");
            std::process::exit(1);
        }
    }
}

fn run_tool(name: &str, raw_args: &str) {
    let args: serde_json::Value = match serde_json::from_str(raw_args) {
        Ok(value) => value,
        Err(error) => {
            eprintln!("Argumentos JSON inválidos: {error}");
            std::process::exit(2);
        }
    };
    let root = current_root();
    let runtime = ToolRuntime::new(root);
    match runtime.execute(name, &args) {
        Ok(output) => {
            println!("{}", output.plain_text());
            if output.is_error {
                std::process::exit(1);
            }
        }
        Err(error) => {
            eprintln!(
                "[{}] {}",
                format!("{:?}", error.code).to_uppercase(),
                error.message
            );
            std::process::exit(1);
        }
    }
}

fn run_diff(old: &str, new: &str) {
    let root = current_root();
    let runtime = ToolRuntime::new(root);
    match runtime.execute(
        "diff",
        &serde_json::json!({"old_path": old, "new_path": new}),
    ) {
        Ok(output) => println!("{}", output.plain_text()),
        Err(error) => {
            eprintln!(
                "[{}] {}",
                format!("{:?}", error.code).to_uppercase(),
                error.message
            );
            std::process::exit(1);
        }
    }
}

fn run_handoff(session: Option<&str>, workspace: Option<&str>) {
    let root = workspace
        .map(|raw| {
            let path = std::path::PathBuf::from(raw);
            if path.is_absolute() {
                path
            } else {
                current_root().join(path)
            }
        })
        .unwrap_or_else(current_root);
    let paths = Paths::from_env();
    let store = match Store::open(&paths.db_path()) {
        Ok(store) => store,
        Err(error) => {
            eprintln!("No se pudo abrir la base: {error}");
            std::process::exit(1);
        }
    };
    let session_id = match session {
        Some(id) => id.to_string(),
        None => store
            .list_sessions()
            .ok()
            .and_then(|rows| rows.into_iter().next().map(|row| row.id))
            .unwrap_or_default(),
    };
    if session_id.trim().is_empty() {
        eprintln!("No hay sesiones guardadas; indica una con --session <id>.");
        std::process::exit(2);
    }
    let messages = match store.list_messages(&session_id) {
        Ok(messages) => messages,
        Err(error) => {
            eprintln!("No se pudieron leer los mensajes de la sesión: {error}");
            std::process::exit(1);
        }
    };
    if messages.is_empty() {
        eprintln!("La sesión '{session_id}' no existe o no tiene mensajes.");
        std::process::exit(2);
    }
    let history: Vec<serde_json::Value> = messages
        .into_iter()
        .map(|message| serde_json::json!({"role": message.role, "content": message.content}))
        .collect();
    let memories: Vec<String> = store
        .list_memories(None)
        .unwrap_or_default()
        .into_iter()
        .map(|entry| format!("[{}] {}", entry.scope, entry.text))
        .collect();
    let todos: Vec<String> = store
        .load_todos(&session_id)
        .unwrap_or_default()
        .into_iter()
        .map(|item| format!("[{}] {}", item.status.as_str(), item.content))
        .collect();
    let document =
        kitsune_core::handoff::build_handoff(&root, &session_id, &history, &memories, &todos);
    match kitsune_core::handoff::save_handoff(&root, &session_id, &document) {
        Ok(path) => println!("Handoff guardado en {}", path.display()),
        Err(error) => {
            eprintln!("No se pudo guardar el handoff: {error}");
            std::process::exit(1);
        }
    }
}

fn run_export(session: &str, ansi: bool, output: Option<&str>) {
    let paths = Paths::from_env();
    let store = match Store::open(&paths.db_path()) {
        Ok(store) => store,
        Err(error) => {
            eprintln!("No se pudo abrir la base: {error}");
            std::process::exit(1);
        }
    };
    let messages = match store.list_messages(session) {
        Ok(messages) if !messages.is_empty() => messages,
        Ok(_) => {
            eprintln!("La sesión '{session}' no existe o no tiene mensajes.");
            std::process::exit(2);
        }
        Err(error) => {
            eprintln!("No se pudieron leer los mensajes: {error}");
            std::process::exit(1);
        }
    };
    let title = store
        .list_sessions()
        .ok()
        .and_then(|sessions| sessions.into_iter().find(|row| row.id == session))
        .map(|row| row.title)
        .unwrap_or_else(|| session.to_string());
    let mut markdown = format!("# Kitsune — {title}\n\n");
    for message in messages {
        let heading = match message.role.as_str() {
            "user" => "Usuario",
            "assistant" => "Kitsune",
            other => other,
        };
        markdown.push_str(&format!("## {heading}\n\n{}\n\n", message.content.trim()));
    }
    let (rendered, backend) = extras::render_markdown(&markdown, !ansi);
    eprintln!("[export] render: {backend}");
    match output {
        Some(path) => {
            if let Err(error) = std::fs::write(path, rendered) {
                eprintln!("No se pudo escribir {path}: {error}");
                std::process::exit(1);
            }
            println!("Exportado a {path}");
        }
        None => print!("{rendered}"),
    }
}

fn parse_preview_range(spec: &str) -> Option<(u32, u32)> {
    let mut parts = spec.split(':');
    let first = parts.next()?;
    if first.trim().is_empty() && parts.clone().next().is_none() {
        return None;
    }
    let start = if first.trim().is_empty() {
        1
    } else {
        first.trim().parse::<u32>().ok()?
    };
    let end = match parts.next() {
        None => u32::MAX,
        Some(raw) if raw.trim().is_empty() => u32::MAX,
        Some(raw) => raw.trim().parse::<u32>().ok()?,
    };
    let start = start.max(1);
    Some((start, end.max(start)))
}

fn run_preview(file: &str, range: Option<&str>) {
    let parsed = range.and_then(parse_preview_range);
    let root = current_root();
    match extras::preview_file(&root, file, parsed) {
        Ok((text, backend)) => {
            eprintln!("[preview] {backend}");
            println!("{text}");
        }
        Err(error) => {
            eprintln!(
                "[{}] {}",
                format!("{:?}", error.code).to_uppercase(),
                error.message
            );
            std::process::exit(1);
        }
    }
}

fn run_learn(apply: bool, budget: usize, max_age_days: u64) {
    let root = current_root();
    let paths = Paths::from_env();
    let store = match Store::open(&paths.db_path()) {
        Ok(store) => store,
        Err(error) => {
            eprintln!("No se pudo abrir la base: {error}");
            std::process::exit(1);
        }
    };
    if apply {
        match learning::curate(&root, &store, budget, max_age_days) {
            Ok(report) => {
                println!(
                    "Curación aplicada: memoria {} → {} (duplicados {}, presupuesto {}), skills archivadas: {}",
                    report.consolidation.before,
                    report.consolidation.after,
                    report.consolidation.removed_duplicates,
                    report.consolidation.removed_over_budget,
                    if report.archived.is_empty() {
                        "ninguna".to_string()
                    } else {
                        report.archived.join(", ")
                    }
                );
            }
            Err(error) => {
                eprintln!("No se pudo curar: {error}");
                std::process::exit(1);
            }
        }
    }
    let status = learning::learning_status(&root, &store, budget);
    println!(
        "Memoria: {}/{} recuerdos",
        status.memories, status.memory_budget
    );
    println!(
        "Skills: {}",
        if status.skills.is_empty() {
            "ninguna".to_string()
        } else {
            status.skills.join(", ")
        }
    );
    println!(
        "Reglas: {}",
        if status.rules.is_empty() {
            "ninguna".to_string()
        } else {
            status.rules.join(", ")
        }
    );
    println!("Skills archivadas: {}", status.archived_skills);
    if let Ok(events) = store.list_learning_events(3) {
        for event in events {
            println!(
                "  [{}] {} — {}",
                event.created_at, event.action, event.detail
            );
        }
    }
}

fn run_pod(objective: &str, touched: usize, sensitive: bool, run: bool) {
    let root = current_root();
    let contract = kitsune_core::pod::build_contract(&root, objective, touched, sensitive);
    let plan = kitsune_core::pod::build_plan(&contract);
    println!("Objetivo: {}", contract.objective);
    println!("Nivel POD: {}", contract.level);
    println!("Plan:");
    for (index, step) in plan.steps.iter().enumerate() {
        println!("  {}. {step}", index + 1);
    }
    println!("DoD:");
    for item in &contract.definition_of_done {
        println!("  - {item}");
    }
    println!("Checks:");
    for check in &contract.checks {
        println!("  - {check}");
    }
    if !run {
        return;
    }
    let runtime = ToolRuntime::new(&root);
    let result =
        kitsune_core::pod::run_checks(&runtime, objective, contract.level, &contract.checks);
    println!("\nResultados:");
    for check in &result.results {
        let mark = if check.passed { "OK" } else { "FALLO" };
        println!(
            "  [{mark}] {}\n    {}",
            check.check,
            check.summary.replace('\n', "\n    ")
        );
    }
    let paths = Paths::from_env();
    if let Ok(store) = Store::open(&paths.db_path()) {
        let plan_json = serde_json::to_string(&plan).unwrap_or_else(|_| "{}".to_string());
        let checks_json =
            serde_json::to_string(&result.results).unwrap_or_else(|_| "[]".to_string());
        match store.record_pod_run(
            "cli",
            objective,
            contract.level,
            &plan_json,
            &checks_json,
            result.passed,
        ) {
            Ok(id) => println!("Ejecución POD registrada con id {id}."),
            Err(error) => eprintln!("Aviso: no se registró la ejecución POD: {error}"),
        }
    }
    if result.passed {
        println!("POD OK");
    } else {
        println!("POD CON FALLOS");
        std::process::exit(1);
    }
}

fn run_mcp(action: Option<McpAction>) {
    let root = current_root();
    match action.unwrap_or(McpAction::List { json: false }) {
        McpAction::List { json } => {
            let configs = kitsune_core::mcp::load_mcp_config(&root);
            if configs.is_empty() {
                if json {
                    println!("[]");
                } else {
                    println!("Sin servidores MCP en .kitsune/mcp.json");
                }
                return;
            }
            let discoveries = kitsune_core::mcp::discover_tools(&root);
            for config in &configs {
                let found = discoveries.iter().find(|item| item.server == config.name);
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(found.unwrap_or(
                            &kitsune_core::mcp::McpDiscovery {
                                server: config.name.clone(),
                                tools: Vec::new(),
                                error: Some("deshabilitado".to_string()),
                            }
                        ))
                        .unwrap_or_else(|_| "{}".to_string())
                    );
                    continue;
                }
                println!(
                    "{} [{}] — {} {}",
                    config.name,
                    if config.enabled {
                        "activo"
                    } else {
                        "deshabilitado"
                    },
                    config.command,
                    config.args.join(" ")
                );
                if let Some(found) = found {
                    for tool in &found.tools {
                        println!(
                            "  · {} — {}",
                            tool.name,
                            tool.description.chars().take(90).collect::<String>()
                        );
                    }
                    if let Some(error) = &found.error {
                        println!("  ! {error}");
                    }
                }
            }
        }
        McpAction::Call { server, tool, args } => {
            let Some(config) = kitsune_core::mcp::load_mcp_config(&root)
                .into_iter()
                .find(|item| item.name == server)
            else {
                eprintln!("No existe el servidor MCP '{server}' en .kitsune/mcp.json");
                std::process::exit(2);
            };
            let arguments: serde_json::Value = match serde_json::from_str(&args) {
                Ok(value) => value,
                Err(error) => {
                    eprintln!("Argumentos JSON inválidos: {error}");
                    std::process::exit(2);
                }
            };
            let result = (|| -> Result<serde_json::Value, String> {
                use kitsune_core::mcp::{McpClient, StdioTransport};
                let transport = StdioTransport::spawn(&config, &root)?;
                let mut client = McpClient::new(transport);
                client.initialize()?;
                client.call_tool(&tool, arguments)
            })();
            match result {
                Ok(value) => println!(
                    "{}",
                    serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string())
                ),
                Err(error) => {
                    eprintln!("[mcp] {error}");
                    std::process::exit(1);
                }
            }
        }
    }
}

fn run_lsp(json: bool) {
    let root = current_root();
    let configs = kitsune_core::lsp::load_lsp_config(&root);
    if configs.is_empty() {
        if json {
            println!("[]");
        } else {
            println!("Sin servidores LSP en .kitsune/lsp.json");
        }
        return;
    }
    let discoveries = kitsune_core::lsp::discover_servers(&root);
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&discoveries).unwrap_or_else(|_| "[]".to_string())
        );
        return;
    }
    for config in &configs {
        match discoveries.iter().find(|item| item.server == config.name) {
            Some(found) => {
                if let Some(error) = &found.error {
                    println!("{} ({}): error — {error}", found.server, found.language);
                } else {
                    let caps = found
                        .capabilities
                        .as_ref()
                        .map(|value| value.to_string())
                        .unwrap_or_else(|| "{}".to_string());
                    println!(
                        "{} ({}): listo — capacidades {}",
                        found.server,
                        found.language,
                        caps.chars().take(120).collect::<String>()
                    );
                }
            }
            None => println!("{} ({}): deshabilitado", config.name, config.language),
        }
    }
}

fn run_sessions(action: Option<SessionAction>) {
    let paths = Paths::from_env();
    let store = match Store::open(&paths.db_path()) {
        Ok(store) => store,
        Err(error) => {
            eprintln!("No se pudo abrir la base: {error}");
            std::process::exit(1);
        }
    };
    match action.unwrap_or(SessionAction::List { json: false }) {
        SessionAction::List { json } => {
            let sessions = store.list_sessions().unwrap_or_default();
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&sessions).unwrap_or_else(|_| "[]".to_string())
                );
                return;
            }
            if sessions.is_empty() {
                println!("No hay sesiones guardadas en {}", paths.db_path().display());
                return;
            }
            println!("{:24} {:30} {:14} ACTUALIZADA", "ID", "TÍTULO", "MODELO");
            for session in sessions {
                println!(
                    "{:24} {:30} {:14} {}",
                    session.id, session.title, session.model, session.updated_at
                );
            }
        }
        SessionAction::Delete { id } => match store.delete_session(&id) {
            Ok(true) => println!("Sesión {id} eliminada."),
            Ok(false) => {
                eprintln!("No existe la sesión {id}.");
                std::process::exit(2);
            }
            Err(error) => {
                eprintln!("No se pudo borrar la sesión: {error}");
                std::process::exit(1);
            }
        },
        SessionAction::Rename { id, title } => match store.rename_session(&id, &title) {
            Ok(true) => println!("Sesión {id} renombrada a «{title}»."),
            Ok(false) => {
                eprintln!("No existe la sesión {id}.");
                std::process::exit(2);
            }
            Err(error) => {
                eprintln!("No se pudo renombrar la sesión: {error}");
                std::process::exit(1);
            }
        },
        SessionAction::Fork { id, title } => {
            let source_title = store
                .list_sessions()
                .unwrap_or_default()
                .into_iter()
                .find(|row| row.id == id)
                .map(|row| row.title);
            let Some(source_title) = source_title else {
                eprintln!("No existe la sesión {id}.");
                std::process::exit(2);
            };
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0);
            let new_id = format!("{id}-fork-{stamp}");
            let new_title = title.unwrap_or_else(|| format!("{source_title} (copia)"));
            match store.fork_session(&id, &new_id, &new_title) {
                Ok(true) => println!("Sesión bifurcada: {new_id} — {new_title}"),
                Ok(false) => {
                    eprintln!("No existe la sesión {id}.");
                    std::process::exit(2);
                }
                Err(error) => {
                    eprintln!("No se pudo bifurcar la sesión: {error}");
                    std::process::exit(1);
                }
            }
        }
    }
}

fn run_undo(list: bool, id: Option<u64>, workspace: Option<&str>) {
    let log = Paths::from_env().checkpoints_path();
    if list {
        let entries = checkpoint::load(&log);
        if entries.is_empty() {
            println!("No hay checkpoints guardados.");
            return;
        }
        for entry in entries {
            let action = if entry.existed { "restaura" } else { "elimina" };
            println!(
                "#{}  {}  sesión={}  turno={}  ({action})",
                entry.id, entry.path, entry.session_id, entry.turn_id
            );
        }
        return;
    }
    let root = workspace
        .map(std::path::PathBuf::from)
        .unwrap_or_else(current_root);
    let root = std::fs::canonicalize(&root).unwrap_or(root);
    let result = match id {
        Some(id) => checkpoint::revert(&root, &log, id).map(Some),
        None => checkpoint::revert_last(&root, &log),
    };
    match result {
        Ok(Some(entry)) => println!(
            "Deshecho checkpoint #{}: {} ({}).",
            entry.id,
            entry.path,
            if entry.existed {
                "contenido restaurado"
            } else {
                "archivo eliminado"
            }
        ),
        Ok(None) => println!("No hay checkpoints para deshacer."),
        Err(error) => {
            eprintln!("No se pudo deshacer: {error}");
            std::process::exit(1);
        }
    }
}

fn run_commands(json: bool) {
    let root = current_root();
    let global = Paths::from_env().commands_dir();
    let items = commands::load_commands(&root, Some(&global));
    if json {
        let value: Vec<serde_json::Value> = items
            .iter()
            .map(|command| {
                serde_json::json!({
                    "name": command.name,
                    "description": command.description,
                    "source": command.source,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&value).unwrap_or_else(|_| "[]".to_string())
        );
        return;
    }
    if items.is_empty() {
        println!(
            "Sin comandos personalizados en .kitsune/commands/*.md ni en {}",
            global.display()
        );
        return;
    }
    for command in items {
        println!(
            "/{} — {} ({})",
            command.name, command.description, command.source
        );
    }
}

fn run_memory() {
    let paths = Paths::from_env();
    match Store::open(&paths.db_path()) {
        Ok(store) => {
            let entries = store.list_memories(None).unwrap_or_default();
            if entries.is_empty() {
                println!("Sin recuerdos guardados.");
                return;
            }
            for entry in entries {
                println!("[{}] #{} {}", entry.scope, entry.id, entry.text);
            }
        }
        Err(error) => eprintln!("No se pudo abrir la base: {error}"),
    }
}

fn run_doctor(json: bool) {
    let report = tools::doctor(tools::platform_key());
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".to_string())
        );
        return;
    }

    println!("{APP_NAME} {}", kitsune_core::VERSION);
    println!("Plataforma: {}", report.platform);
    match &report.manifest_path {
        Some(path) => println!("Manifiesto: {path}"),
        None => println!("Manifiesto: no encontrado (blood-tools.lock.json)"),
    }
    println!("Blood fijado: {}", report.blood_toolchain);

    if report.binaries.is_empty() {
        println!("Sin binarios declarados para esta plataforma.");
        return;
    }

    let ready = report
        .binaries
        .iter()
        .filter(|b| b.state == BinaryState::Ready)
        .count();
    let total = report.binaries.len();
    println!();
    println!(
        "{:12} {:10} {:10} {:>7}  DETALLE",
        "BINARIO", "ESTADO", "ORIGEN", "REQ"
    );
    for binary in &report.binaries {
        let state = match binary.state {
            BinaryState::Ready => "listo",
            BinaryState::Missing => "ausente",
            BinaryState::HashMismatch => "hash mal",
        };
        println!(
            "{:12} {:10} {:10} {:>7}  {}",
            binary.name,
            state,
            binary.source,
            if binary.required { "sí" } else { "no" },
            binary.detail
        );
    }
    println!();
    println!("Resumen: {ready}/{total} binarios listos.");
}

fn print_tools_table(descriptors: &[ToolDescriptor]) {
    println!(
        "{:12} {:14} {:8} DESCRIPCIÓN",
        "HERRAMIENTA", "IMPLEMENTACIÓN", "ESTADO"
    );
    for tool in descriptors {
        println!(
            "{:12} {:14} {:8} {}",
            tool.name,
            tool.implementation,
            if tool.available { "activa" } else { "planes" },
            tool.description
        );
    }
}

fn run_tools(json: bool) {
    let descriptors = tools::catalog_status();
    if json {
        let value: Vec<serde_json::Value> = descriptors
            .iter()
            .map(|tool| {
                serde_json::json!({
                    "name": tool.name,
                    "description": tool.description,
                    "implementation": tool.implementation,
                    "available": tool.available,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&value).unwrap_or_else(|_| "[]".to_string())
        );
        return;
    }
    print_tools_table(&descriptors);
}

fn run_repl(mode_arg: &str) {
    let mut mode = AgentMode::parse(mode_arg).unwrap_or_else(|| {
        eprintln!("Modo desconocido '{mode_arg}'; uso code.");
        AgentMode::Code
    });
    println!("{APP_NAME} {} — REPL", kitsune_core::VERSION);
    println!(
        "Comandos: /ayuda, /modo [plan|code], /undo, /comandos, /costo, /sesiones, /version, /salir."
    );
    println!();

    let paths = Paths::from_env();
    let _ = paths.ensure_dirs();
    let checkpoint_log = paths.checkpoints_path();
    let global_commands = paths.commands_dir();
    let store = match Store::open(&paths.db_path()) {
        Ok(store) => Some(store),
        Err(error) => {
            eprintln!("Aviso: sin persistencia SQLite ({error})");
            None
        }
    };
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let session_id = format!("session-{stamp}");
    let provider = kitsune_core::llm::from_env();
    let root = std::fs::canonicalize(current_root()).unwrap_or_else(|_| current_root());
    let runtime = ToolRuntime::new(&root);
    let policy = PermissionPolicy::new(permissions::load_project_rules(&root), false);
    let real_agent = AgentProvider::from_env();
    let provider_name = real_agent
        .as_ref()
        .map(|agent| agent.name().to_string())
        .unwrap_or_else(|| provider.name().to_string());
    let provider_model = real_agent
        .as_ref()
        .map(|agent| agent.model().to_string())
        .unwrap_or_else(|| provider.model().to_string());

    if let Some(store) = &store {
        let _ = store.create_session(
            &session_id,
            "Sesión de REPL",
            &format!("{provider_name} · {provider_model}"),
        );
        println!("Sesión: {session_id} ({})", paths.db_path().display());
    }
    println!("Proveedor: {provider_name} ({provider_model})");
    println!("Modo: {}", mode.label_es());
    if real_agent.is_some() {
        println!("Herramientas activas con aprobación interactiva ([s]/[t]/[p]/[n]).");
    } else if provider_name != "local" {
        println!("Nota: el bucle de herramientas requiere OPENAI_API_KEY, NVIDIA_API_KEY o ANTHROPIC_API_KEY; este proveedor responde sin herramientas.");
    }

    let mut engine = Engine::new(&session_id, "echo · local");
    let mut history = Vec::new();
    let stdin = io::stdin();
    let mut stdout = io::stdout();

    loop {
        print!("tú> ");
        let _ = stdout.flush();
        let mut line = String::new();
        match stdin.lock().read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(error) => {
                eprintln!("Error leyendo la entrada: {error}");
                break;
            }
        }
        let text = line.trim();
        if text.is_empty() {
            continue;
        }
        if text == "/salir" || text == "/exit" || text == "salir" {
            break;
        }
        if text == "/ayuda" || text == "/help" {
            println!(
                "Comandos: /ayuda, /modo [plan|code], /plan, /code, /undo, /handoff, /comandos, /costo, /sesiones, /version, /salir."
            );
            println!("También puedes invocar comandos personalizados: /nombre argumentos.");
            continue;
        }
        if text == "/version" {
            println!("{APP_NAME} {}", kitsune_core::VERSION);
            continue;
        }
        if text == "/costo" || text == "/cost" {
            if let Some(store) = &store {
                match store.total_cost() {
                    Ok((input, output, cost)) => {
                        println!("Uso acumulado: {input} tokens de entrada, {output} de salida, ${cost:.4}.");
                    }
                    Err(error) => eprintln!("No se pudo leer el uso: {error}"),
                }
            }
            continue;
        }
        if text == "/sesiones" || text == "/sessions" {
            if let Some(store) = &store {
                for session in store.list_sessions().unwrap_or_default() {
                    println!(
                        "{}  {}  ({})",
                        session.id, session.title, session.updated_at
                    );
                }
            }
            continue;
        }
        if text == "/modo" || text.starts_with("/modo ") {
            let arg = text.strip_prefix("/modo").unwrap_or("").trim();
            if arg.is_empty() {
                println!("Modo actual: {} ({})", mode.label_es(), mode.as_str());
            } else if let Some(next) = AgentMode::parse(arg) {
                mode = next;
                println!("Modo: {} ({})", mode.label_es(), mode.as_str());
            } else {
                println!("Modo inválido. Usa plan o code.");
            }
            continue;
        }
        if let Some(next) = match text {
            "/plan" => Some(AgentMode::Plan),
            "/code" => Some(AgentMode::Code),
            _ => None,
        } {
            mode = next;
            println!("Modo: {} ({})", mode.label_es(), mode.as_str());
            continue;
        }
        if text == "/undo" {
            match checkpoint::revert_last(&root, &checkpoint_log) {
                Ok(Some(entry)) => println!(
                    "Deshecho checkpoint #{}: {} ({}).",
                    entry.id,
                    entry.path,
                    if entry.existed {
                        "contenido restaurado"
                    } else {
                        "archivo eliminado"
                    }
                ),
                Ok(None) => println!("No hay checkpoints para deshacer."),
                Err(error) => eprintln!("No se pudo deshacer: {error}"),
            }
            continue;
        }
        if text == "/handoff" {
            let memories: Vec<String> = store
                .as_ref()
                .and_then(|store| store.list_memories(None).ok())
                .unwrap_or_default()
                .into_iter()
                .map(|entry| format!("[{}] {}", entry.scope, entry.text))
                .collect();
            let todos: Vec<String> = store
                .as_ref()
                .and_then(|store| store.load_todos(&session_id).ok())
                .unwrap_or_default()
                .into_iter()
                .map(|item| format!("[{}] {}", item.status.as_str(), item.content))
                .collect();
            let document = kitsune_core::handoff::build_handoff(
                &root,
                &session_id,
                &history,
                &memories,
                &todos,
            );
            match kitsune_core::handoff::save_handoff(&root, &session_id, &document) {
                Ok(path) => println!("Handoff guardado en {}", path.display()),
                Err(error) => eprintln!("No se pudo guardar el handoff: {error}"),
            }
            continue;
        }
        if text == "/comandos" || text == "/commands" {
            let items = commands::load_commands(&root, Some(&global_commands));
            if items.is_empty() {
                println!("Sin comandos personalizados en .kitsune/commands/*.md");
            } else {
                for command in items {
                    println!("/{} — {}", command.name, command.description);
                }
            }
            continue;
        }

        let mut outgoing = text.to_string();
        if text.starts_with('/') {
            match commands::resolve_invocation(&root, Some(&global_commands), text) {
                Some((name, expanded)) => {
                    println!("[comando /{name}]");
                    outgoing = expanded;
                }
                None => {
                    println!("Comando desconocido. Usa /ayuda o /comandos.");
                    continue;
                }
            }
        }

        if let Some(store) = &store {
            let _ = store.append_message(&session_id, "user", &outgoing);
        }
        print!("kitsune> ");
        let _ = stdout.flush();
        let mut reply = String::new();
        let mut reported_error = false;
        if let Some(agent_provider) = &real_agent {
            println!();
            let context = project_context(&root, &outgoing, store.as_ref(), pod_enabled_now());
            let options = AgentRunOptions {
                mode,
                store: store.as_ref(),
                session_id: &session_id,
                checkpoint_log: Some(&checkpoint_log),
                json: false,
            };
            match run_agent_turn(
                agent_provider,
                &runtime,
                &policy,
                &mut history,
                &outgoing,
                &context,
                &options,
            ) {
                Ok(outcome) => {
                    reply = outcome.text;
                    if let Some(store) = &store {
                        let _ = store.record_usage(
                            &session_id,
                            agent_provider.name(),
                            agent_provider.model(),
                            outcome.input_tokens,
                            outcome.output_tokens,
                            outcome.cost_usd,
                        );
                    }
                }
                Err(error) => {
                    reported_error = true;
                    eprintln!("[error] {error}");
                }
            }
            println!();
        } else if provider.name() == "local" {
            for event in engine.echo_turn(text) {
                match event {
                    AgentEvent::TextDelta { delta, .. } => {
                        reply.push_str(&delta);
                        print!("{delta}");
                        let _ = stdout.flush();
                    }
                    AgentEvent::Error { message, .. } => {
                        reported_error = true;
                        eprintln!("\n[error] {message}");
                    }
                    _ => {}
                }
            }
            println!();
        } else {
            match provider.stream_turn(text) {
                Ok(chunks) => {
                    for chunk in chunks {
                        reply.push_str(&chunk);
                        print!("{chunk}");
                        let _ = stdout.flush();
                    }
                }
                Err(error) => {
                    reported_error = true;
                    eprintln!("\n[error] {error}");
                }
            }
            println!();
        }
        if let Some(store) = &store {
            let _ = store.append_message(&session_id, "assistant", &reply);
        }
        let _ = reported_error;
        println!();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parsea_rangos_de_preview() {
        assert_eq!(parse_preview_range("2:3"), Some((2, 3)));
        assert_eq!(parse_preview_range("2"), Some((2, u32::MAX)));
        assert_eq!(parse_preview_range(":3"), Some((1, 3)));
        assert_eq!(parse_preview_range("0:0"), Some((1, 1)));
        assert_eq!(parse_preview_range("5:2"), Some((5, 5)));
        assert_eq!(parse_preview_range(""), None);
        assert_eq!(parse_preview_range("abc"), None);
        assert_eq!(parse_preview_range("2:xyz"), None);
    }

    #[test]
    fn normaliza_respuestas_de_aprobacion() {
        assert_eq!(approval_from_answer(" s "), ApprovalDecision::AllowOnce);
        assert_eq!(approval_from_answer("SÍ"), ApprovalDecision::AllowOnce);
        assert_eq!(approval_from_answer("t"), ApprovalDecision::AllowSession);
        assert_eq!(
            approval_from_answer("proyecto"),
            ApprovalDecision::AllowProject
        );
        assert_eq!(approval_from_answer("no"), ApprovalDecision::Deny);
        assert_eq!(approval_from_answer(""), ApprovalDecision::Deny);
    }
}
