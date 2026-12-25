//! Pruebas de integración de H2 contra los binarios Blood reales de
//! `target/blood-tools/windows-x64` (o del sistema si faltan).

use std::path::PathBuf;

use kitsune_core::permissions::{Decision, PermissionPolicy, Rule};
use kitsune_core::tools::{ToolRuntime, ToolsConfig};
use serde_json::json;

fn temp_workspace(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "kitsune-v2-it-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::create_dir_all(dir.join("docs")).unwrap();
    std::fs::create_dir_all(dir.join(".git")).unwrap();
    std::fs::write(
        dir.join("src/main.rs"),
        "fn main() {\n    let saludo = \"hola kitsune\";\n    println!(\"{}\", saludo);\n}\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("src/lib.rs"),
        "pub fn buscar() -> &'static str { \"kitsune\" }\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("docs/nota.md"),
        "# Nota\n\nTODO: documentar kitsune\n",
    )
    .unwrap();
    std::fs::write(dir.join(".gitignore"), "ignorado/\n*.tmp\n").unwrap();
    std::fs::create_dir_all(dir.join("ignorado")).unwrap();
    std::fs::write(
        dir.join("ignorado/secreto.rs"),
        "const KITSUNE: &str = \"kitsune\";\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("datos.json"),
        r#"{"proyecto":"kitsune","tags":["rust","slint","blood"],"version":[2,0]}"#,
    )
    .unwrap();
    dir
}

fn runtime(root: &PathBuf) -> ToolRuntime {
    ToolRuntime::new(root).with_shims_dir(root.join(".kitsune-shims"))
}

#[test]
fn grep_con_bgrep_json() {
    let root = temp_workspace("grep");
    let rt = runtime(&root);
    let out = rt
        .execute(
            "grep",
            &json!({"pattern": "kitsune", "path": ".", "ignore_case": true}),
        )
        .unwrap();
    let text = out.plain_text();
    assert!(out.metadata.backend == "blood:bgrep" || out.metadata.backend == "sistema:rg");
    assert!(text.contains("src/main.rs:2:"), "salida: {text}");
    assert!(text.contains("docs/nota.md:3:"), "salida: {text}");
    assert!(
        !text.contains("ignorado/"),
        "debe respetar .gitignore: {text}"
    );
    assert!(!out.is_error);

    let none = rt
        .execute("grep", &json!({"pattern": "zzz_no_existe"}))
        .unwrap();
    assert!(none.plain_text().contains("Sin coincidencias"));
    let bad = rt.execute("grep", &json!({"pattern": "("})).unwrap_err();
    assert_eq!(bad.code, kitsune_core::tools::ToolErrorCode::InvalidArgs);
    let esc = rt
        .execute("grep", &json!({"pattern": "x", "path": "../../"}))
        .unwrap_err();
    assert_eq!(esc.code, kitsune_core::tools::ToolErrorCode::NotAllowed);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn glob_con_bfd() {
    let root = temp_workspace("glob");
    let rt = runtime(&root);
    let out = rt
        .execute("glob", &json!({"pattern": "*.rs", "path": "src"}))
        .unwrap();
    let text = out.plain_text();
    assert!(out.metadata.backend == "blood:bfd" || out.metadata.backend == "sistema:fd");
    assert!(text.contains("main.rs"), "salida: {text}");
    assert!(text.contains("lib.rs"), "salida: {text}");

    let rust = rt
        .execute("glob", &json!({"extensions": ["json"]}))
        .unwrap();
    assert!(rust.plain_text().contains("datos.json"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn json_query_con_bjq() {
    let root = temp_workspace("bjq");
    let rt = runtime(&root);
    let out = rt
        .execute(
            "json_query",
            &json!({"filter": ".proyecto, .tags[]", "files": ["datos.json"]}),
        )
        .unwrap();
    let text = out.plain_text();
    assert!(out.metadata.backend == "blood:bjq" || out.metadata.backend == "sistema:jq");
    assert!(text.contains("\"kitsune\""));
    assert!(text.contains("\"slint\""));
    let bad = rt
        .execute(
            "json_query",
            &json!({"filter": ".[", "files": ["datos.json"]}),
        )
        .unwrap_err();
    assert_eq!(bad.code, kitsune_core::tools::ToolErrorCode::InvalidArgs);
    let missing = rt
        .execute("json_query", &json!({"filter": "."}))
        .unwrap_err();
    assert_eq!(
        missing.code,
        kitsune_core::tools::ToolErrorCode::InvalidArgs
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn disk_usage_y_code_stats() {
    let root = temp_workspace("stats");
    let rt = runtime(&root);
    let du = rt
        .execute("disk_usage", &json!({"path": ".", "top": 3}))
        .unwrap();
    assert_eq!(du.metadata.backend, "blood:bdu");
    assert!(du.plain_text().contains("Uso de disco"));
    assert!(du.metadata.extra.get("raw").is_some());

    let loc = rt
        .execute("code_stats", &json!({"path": ".", "sort": "code"}))
        .unwrap();
    assert_eq!(loc.metadata.backend, "blood:blood-loc");
    let text = loc.plain_text();
    assert!(text.contains("Rust"), "salida: {text}");
    assert!(text.contains("TOTAL"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn fs_tools_y_permisos() {
    let root = temp_workspace("fs");
    let rt = runtime(&root);
    rt.execute(
        "write",
        &json!({"path": "nuevo.txt", "content": "hola\nmundo\n"}),
    )
    .unwrap();
    let read = rt
        .execute(
            "read",
            &json!({"path": "nuevo.txt", "offset": 2, "limit": 1}),
        )
        .unwrap();
    assert!(read.plain_text().contains("2\tmundo"));
    rt.execute(
        "edit",
        &json!({"path": "nuevo.txt", "old": "mundo", "new": "Kitsune"}),
    )
    .unwrap();
    assert!(rt
        .execute("read", &json!({"path": "nuevo.txt"}))
        .unwrap()
        .plain_text()
        .contains("Kitsune"));

    let policy = PermissionPolicy::new(vec![Rule::new("nuevo.txt", Decision::Deny)], true);
    let denied = rt
        .execute_with_policy(
            "write",
            &json!({"path": "nuevo.txt", "content": "x"}),
            &policy,
        )
        .unwrap_err();
    assert_eq!(denied.code, kitsune_core::tools::ToolErrorCode::NotAllowed);
    let ask_policy = PermissionPolicy::new(vec![], false);
    let ask = rt
        .execute_with_policy("read", &json!({"path": "nuevo.txt"}), &ask_policy)
        .unwrap_err();
    assert_eq!(ask.code, kitsune_core::tools::ToolErrorCode::NotAllowed);
    let allow = PermissionPolicy::new(vec![Rule::new("nuevo.txt", Decision::Allow)], false);
    assert!(rt
        .execute_with_policy("read", &json!({"path": "nuevo.txt"}), &allow)
        .is_ok());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn shell_usa_shims_de_blood_y_entorno_saneado() {
    let root = temp_workspace("shell");
    let rt = ToolRuntime::new(&root)
        .with_config(ToolsConfig::default())
        .with_shims_dir(root.join(".shims"));
    let out = rt
        .execute(
            "shell",
            &json!({
                "command": "rg --version; fd --version; bawk --version; echo clave=$env:OPENAI_API_KEY",
                "timeout_ms": 30000,
                "env": {"OPENAI_API_KEY": "no-debe-pasarse"}
            }),
        )
        .unwrap();
    let text = out.plain_text();
    assert!(text.contains("bgrep"), "rg debe resolver a bgrep: {text}");
    assert!(text.contains("bfd"), "fd debe resolver a bfd: {text}");
    assert!(text.contains("bawk"), "bawk debe estar en PATH: {text}");
    assert!(
        !text.contains("no-debe-pasarse"),
        "la clave no debe llegar: {text}"
    );
    let shims_exist = root.join(".shims").join("rg.exe").exists();
    assert!(shims_exist, "debe crear el shim rg.exe");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn csv_query_toml_query_y_diff() {
    let root = temp_workspace("opt");
    std::fs::write(root.join("datos.csv"), "name,age\nAna,30\nLuis,25\n").unwrap();
    std::fs::write(
        root.join("config.toml"),
        "title = \"Demo\"\n[server]\nport = 8080\n",
    )
    .unwrap();
    std::fs::write(root.join("viejo.txt"), "a\nb\nc\n").unwrap();
    std::fs::write(root.join("nuevo.txt"), "a\nB\nc\n").unwrap();
    let rt = runtime(&root);

    let csv = rt
        .execute(
            "csv_query",
            &json!({"file": "datos.csv", "command": "filter", "column": "age", "op": ">", "value": "26"}),
        )
        .unwrap();
    assert_eq!(csv.metadata.backend, "blood:bcsv");
    let csv_text = csv.plain_text();
    assert!(csv_text.contains("Ana"), "csv: {csv_text}");
    assert!(!csv_text.contains("Luis"), "csv: {csv_text}");
    let bad_command = rt
        .execute(
            "csv_query",
            &json!({"file": "datos.csv", "command": "index"}),
        )
        .unwrap_err();
    assert_eq!(
        bad_command.code,
        kitsune_core::tools::ToolErrorCode::InvalidArgs
    );
    let escape = rt
        .execute(
            "csv_query",
            &json!({"file": "../fuera.csv", "command": "count"}),
        )
        .unwrap_err();
    assert_eq!(escape.code, kitsune_core::tools::ToolErrorCode::NotAllowed);

    let toml = rt
        .execute(
            "toml_query",
            &json!({"file": "config.toml", "key": "server.port"}),
        )
        .unwrap();
    assert_eq!(toml.metadata.backend, "blood:btoml");
    assert_eq!(toml.plain_text().trim(), "8080");
    let missing = rt
        .execute(
            "toml_query",
            &json!({"file": "config.toml", "key": "no.existe"}),
        )
        .unwrap_err();
    assert_eq!(
        missing.code,
        kitsune_core::tools::ToolErrorCode::InvalidArgs
    );

    let diff = rt
        .execute(
            "diff",
            &json!({"old_path": "viejo.txt", "new_path": "nuevo.txt"}),
        )
        .unwrap();
    let diff_text = diff.plain_text();
    assert!(
        diff_text.contains("-b") && diff_text.contains("+B"),
        "diff: {diff_text}"
    );
    assert!(diff.metadata.backend == "blood:bdiff" || diff.metadata.backend == "rust:diff");
    let same = rt
        .execute(
            "diff",
            &json!({"old_path": "viejo.txt", "new_path": "viejo.txt"}),
        )
        .unwrap();
    assert!(same.plain_text().contains("Sin diferencias"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn extras_bbat_y_bmd() {
    let root = temp_workspace("extras");
    std::fs::write(
        root.join("muestra.rs"),
        "fn main() {\n    println!(\"hola\");\n}\n",
    )
    .unwrap();
    let (preview, backend) =
        kitsune_core::tools::extras::preview_file(&root, "muestra.rs", Some((1, 2))).unwrap();
    assert!(
        preview.contains("fn main"),
        "preview ({backend}): {preview}"
    );
    assert!(
        preview.contains("println"),
        "preview ({backend}): {preview}"
    );
    assert!(
        !preview.contains('}'),
        "el rango 1:2 no debe incluir la línea 3: {preview}"
    );
    let escaped = kitsune_core::tools::extras::preview_file(&root, "../x.rs", None).unwrap_err();
    assert_eq!(escaped.code, kitsune_core::tools::ToolErrorCode::NotAllowed);

    let (html, backend) =
        kitsune_core::tools::extras::render_markdown("# Título\n\nTexto **fuerte**\n", true);
    assert!(backend == "blood:bmd" || backend == "rust:markdown");
    assert!(html.contains("Título"), "html ({backend}): {html}");
    let filtered = kitsune_core::tools::extras::fuzzy_filter(
        "main",
        &["src/main.rs".into(), "otro.rs".into()],
        5,
    );
    assert_eq!(filtered, vec!["src/main.rs".to_string()]);
    let _ = std::fs::remove_dir_all(&root);
}
