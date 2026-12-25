//! Prueba EN VIVO contra NVIDIA NIM (OpenAI-compatible) con herramientas
//! reales, aprobaciones, archivos y una herramienta MCP por stdio.
//!
//! Ignorada por defecto (no usar red en `cargo test`). Ejecutar con:
//! `cargo test -p kitsune-core --test live_nvidia -- --ignored --nocapture`
//! Requiere `NVIDIA_API_KEY` (o `OPENAI_API_KEY` + `OPENAI_BASE_URL`) en el entorno.

#![cfg(windows)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use kitsune_core::agent::{run_turn_with, ApprovalDecision, ApprovalRequest, TurnConfig};
use kitsune_core::external::{ExternalBackend, ExternalTools};
use kitsune_core::llm::{OpenAiProvider, Provider};
use kitsune_core::permissions::PermissionPolicy;
use kitsune_core::tools::ToolRuntime;
use kitsune_core::AgentEvent;
use serde_json::json;

fn fixture(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("scripts")
        .join("fixtures")
        .join(name);
    std::fs::canonicalize(&path)
        .unwrap_or(path)
        .to_string_lossy()
        .to_string()
}

fn temp_workspace(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "kitsune-v2-live-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(dir.join(".kitsune")).unwrap();
    std::fs::create_dir_all(dir.join("src")).unwrap();
    dir
}

#[test]
#[ignore = "en vivo: requiere NVIDIA_API_KEY y red"]
fn turno_real_con_herramientas_aprobaciones_y_mcp() {
    let Some(provider) = OpenAiProvider::from_env() else {
        panic!("define NVIDIA_API_KEY (o OPENAI_API_KEY) para la prueba en vivo");
    };
    eprintln!(
        "[live] proveedor={} modelo={}",
        provider.name(),
        provider.model()
    );
    let root = temp_workspace("nvidia");
    let nota = "Kitsune V2 usa Blood para sus herramientas CLI.\n";
    std::fs::write(root.join("nota.txt"), nota).unwrap();
    std::fs::write(
        root.join(".kitsune").join("mcp.json"),
        serde_json::to_string_pretty(&json!({
            "servers": [{
                "name": "mock",
                "command": "powershell.exe",
                "args": ["-NoProfile", "-ExecutionPolicy", "Bypass", "-File", fixture("mock_mcp_server.ps1")]
            }]
        }))
        .unwrap(),
    )
    .unwrap();

    let runtime = ToolRuntime::new(&root);
    let policy = PermissionPolicy::default(); // Ask por defecto: cada tool pasa por aprobación
    let mut external = ExternalTools::from_root(&root);
    assert!(
        external.errors().is_empty(),
        "MCP no arrancó: {:?}",
        external.errors()
    );
    assert!(external
        .tools()
        .iter()
        .any(|tool| tool.name == "mcp__mock__suma"));

    let approvals: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let backends: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let approvals_cb = approvals.clone();
    let backends_cb = backends.clone();

    let mut history = Vec::new();
    let mut events: Vec<AgentEvent> = Vec::new();
    let mut on_event = |event: AgentEvent| {
        if let AgentEvent::ToolResult { output, .. } = &event {
            backends_cb
                .lock()
                .unwrap()
                .push(format!("{}:{}", output.metadata.backend, output.is_error));
        }
        events.push(event);
    };
    let mut approve = move |request: &ApprovalRequest| {
        eprintln!(
            "[live] aprobación pedida: {} → {} ({})",
            request.tool, request.target, request.risk
        );
        approvals_cb.lock().unwrap().push(request.tool.clone());
        ApprovalDecision::AllowOnce
    };
    let mut config = TurnConfig::new(&mut on_event, &mut approve);
    config.external = Some(&mut external);
    config.context_budget = 24_000;

    let prompt = "Usa las herramientas en este orden y sin saltarte ninguna: \
1) read sobre nota.txt; \
2) write en copia.txt con el mismo contenido de nota.txt convertido a MAYÚSCULAS; \
3) llama a la herramienta mcp__mock__suma con a=2 y b=3; \
4) responde en una sola frase en español que incluya el resultado de la suma y el nombre del archivo creado.";
    let outcome = run_turn_with(
        &provider,
        &runtime,
        &policy,
        &mut history,
        prompt,
        &mut config,
    )
    .expect("el turno en vivo falló");

    eprintln!("[live] respuesta: {}", outcome.text);
    eprintln!(
        "[live] iteraciones={} tool_calls={} tokens={}/{} coste=${:.6}",
        outcome.iterations,
        outcome.tool_calls,
        outcome.input_tokens,
        outcome.output_tokens,
        outcome.cost_usd
    );
    eprintln!("[live] backends: {:?}", backends.lock().unwrap());
    eprintln!("[live] aprobaciones: {:?}", approvals.lock().unwrap());

    assert!(outcome.input_tokens > 0 && outcome.output_tokens > 0);
    assert!(
        !approvals.lock().unwrap().is_empty(),
        "debe pedir aprobaciones con la política Ask"
    );
    let copia = std::fs::read_to_string(root.join("copia.txt")).expect("copia.txt no fue creado");
    assert_eq!(copia.trim().to_uppercase(), nota.trim().to_uppercase());
    assert!(
        backends
            .lock()
            .unwrap()
            .iter()
            .any(|entry| entry.starts_with("mcp:mock:suma:false")),
        "el modelo debe haber llamado a la herramienta MCP suma"
    );
    assert!(
        outcome.text.contains('5'),
        "la respuesta debe incluir el resultado de la suma (5): {}",
        outcome.text
    );
    drop(external);
    let _ = std::fs::remove_dir_all(&root);
}
