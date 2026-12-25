//! Integración de skills, reglas y módulos Blood del harness.

use std::path::PathBuf;

use kitsune_core::learning::load_rules;
use kitsune_core::skills::load_skills;
use kitsune_core::tools::blood::{blood_run, blood_test, find_blood_binary};
use serde_json::json;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
}

#[test]
fn descubre_skills_y_reglas() {
    let root = repo_root();
    let skills = load_skills(&root);
    let names: Vec<&str> = skills.iter().map(|s| s.name.as_str()).collect();
    assert!(
        names.contains(&"gpui-glass-ui") || names.contains(&"blood-effects"),
        "skills: {names:?}"
    );
    assert!(names.contains(&"blood-effects"), "skills: {names:?}");
    assert!(names.contains(&"pod-workflow"), "skills: {names:?}");

    let rules = load_rules(&root);
    let rule_names: Vec<&str> = rules.iter().map(|r| r.name.as_str()).collect();
    assert!(rule_names.contains(&"security"), "rules: {rule_names:?}");
}

#[test]
fn modulos_blood_validan() {
    let root = repo_root();
    if find_blood_binary(&root).is_none() {
        return;
    }
    let store = std::env::temp_dir().join(format!(
        "kitsune-v2-skillsblood-store-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::create_dir_all(&store);

    for file in ["blood/harness.blood", "blood/audit.blood"] {
        let out = blood_run(&root, &json!({"file": file})).expect("blood_run debe ejecutarse");
        assert!(
            !out.is_error,
            "blood_run falló para {file}: {}",
            out.plain_text()
        );
    }

    let _ = &store;
    let outcome = blood_test(
        &root,
        &json!({"file": "blood/harness.blood", "engine": "vm"}),
    );
    let output = outcome.expect("blood test debe ejecutarse");
    assert!(
        !output.is_error,
        "blood test harness falló: {}",
        output.plain_text()
    );

    let outcome2 = blood_test(&root, &json!({"file": "blood/audit.blood", "engine": "vm"}));
    let output2 = outcome2.expect("blood test audit debe ejecutarse");
    assert!(
        !output2.is_error,
        "blood test audit falló: {}",
        output2.plain_text()
    );

    let _ = std::fs::remove_dir_all(&store);
}
