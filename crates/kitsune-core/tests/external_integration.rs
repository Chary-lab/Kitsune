//! Integración H5: servidores MCP y LSP reales por stdio (fixtures PowerShell)
//! expuestos como herramientas externas del agente.

#![cfg(windows)]

use std::path::{Path, PathBuf};

use kitsune_core::external::{ExternalBackend, ExternalTools};
use serde_json::{json, Value};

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

fn temp_root(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "kitsune-v2-external-it-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(dir.join(".kitsune")).unwrap();
    dir
}

fn write_json(path: &Path, value: &Value) {
    std::fs::write(path, serde_json::to_string_pretty(value).unwrap()).unwrap();
}

#[test]
fn mcp_y_lsp_reales_por_stdio() {
    let root = temp_root("mcp-lsp");
    std::fs::write(
        root.join("muestra.rs"),
        "fn main() {\n    println!(\"hola\");\n}\n",
    )
    .unwrap();
    write_json(
        &root.join(".kitsune").join("mcp.json"),
        &json!({
            "servers": [{
                "name": "mock",
                "command": "powershell.exe",
                "args": ["-NoProfile", "-ExecutionPolicy", "Bypass", "-File", fixture("mock_mcp_server.ps1")]
            }]
        }),
    );
    write_json(
        &root.join(".kitsune").join("lsp.json"),
        &json!([{
            "name": "mock",
            "language": "rust",
            "command": "powershell.exe",
            "args": ["-NoProfile", "-ExecutionPolicy", "Bypass", "-File", fixture("mock_lsp_server.ps1")]
        }]),
    );

    let mut external = ExternalTools::from_root(&root);
    assert!(
        external.errors().is_empty(),
        "errores de arranque MCP/LSP: {:?}",
        external.errors()
    );
    let names: Vec<String> = external.tools().into_iter().map(|tool| tool.name).collect();
    for expected in [
        "mcp__mock__eco",
        "mcp__mock__suma",
        "lsp__mock__hover",
        "lsp__mock__definition",
        "lsp__mock__diagnostics",
    ] {
        assert!(
            names.iter().any(|name| name == expected),
            "faltó {expected} en {names:?}"
        );
    }

    let eco = external
        .call("mcp__mock__eco", &json!({"texto": "hola"}))
        .unwrap();
    assert_eq!(eco.plain_text(), "eco-mcp: hola");
    assert_eq!(eco.metadata.backend, "mcp:mock:eco");
    assert!(!eco.is_error);

    let suma = external
        .call("mcp__mock__suma", &json!({"a": 2, "b": 3}))
        .unwrap();
    assert_eq!(suma.plain_text(), "5");

    let unknown = external.call("mcp__mock__inexistente", &json!({}));
    assert!(unknown.is_err());

    let diagnostics = external
        .call("lsp__mock__diagnostics", &json!({"path": "muestra.rs"}))
        .unwrap();
    assert_eq!(diagnostics.metadata.backend, "lsp:mock:diagnostics");
    assert!(
        diagnostics
            .plain_text()
            .contains("mock-lsp: revisa este archivo"),
        "diagnósticos: {}",
        diagnostics.plain_text()
    );

    let hover = external
        .call(
            "lsp__mock__hover",
            &json!({"path": "muestra.rs", "line": 1, "character": 4}),
        )
        .unwrap();
    assert!(
        hover
            .plain_text()
            .contains("mock-lsp hover en linea 1 columna 4"),
        "hover: {}",
        hover.plain_text()
    );

    let definition = external
        .call(
            "lsp__mock__definition",
            &json!({"path": "muestra.rs", "line": 0, "character": 3}),
        )
        .unwrap();
    assert!(definition.plain_text().contains("muestra.rs"));

    let escaped = external.call(
        "lsp__mock__hover",
        &json!({"path": "../fuera.rs", "line": 0, "character": 0}),
    );
    assert!(
        escaped.is_err(),
        "no debe permitir rutas fuera del workspace"
    );

    let _ = std::fs::remove_dir_all(&root);
}
