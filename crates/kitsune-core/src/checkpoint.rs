//! Checkpoints de escritura: permiten deshacer cambios hechos por `write`/`edit`.
//!
//! El registro vive fuera del workspace (por defecto en `KITSUNE_HOME/checkpoints.json`)
//! y guarda el contenido anterior y posterior de cada archivo tocado.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Máximo de checkpoints conservados (se descartan los más antiguos).
pub const MAX_CHECKPOINTS: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checkpoint {
    pub id: u64,
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub turn_id: String,
    pub path: String,
    pub existed: bool,
    pub before: String,
    pub after: String,
    #[serde(default)]
    pub created_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct CheckpointFile {
    #[serde(default)]
    next_id: u64,
    #[serde(default)]
    entries: Vec<Checkpoint>,
}

fn now_millis() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().to_string())
        .unwrap_or_default()
}

fn normalize_path(raw: &str) -> String {
    let replaced = raw.replace('\\', "/");
    let mut parts: Vec<&str> = Vec::new();
    for part in replaced.split('/') {
        match part {
            "" | "." => {}
            other => parts.push(other),
        }
    }
    parts.join("/")
}

fn read_file(path: &Path) -> CheckpointFile {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

fn write_file(path: &Path, file: &CheckpointFile) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let body = serde_json::to_string_pretty(file).map_err(|error| error.to_string())?;
    std::fs::write(path, format!("{body}\n")).map_err(|error| error.to_string())
}

/// Lista los checkpoints registrados (del más antiguo al más reciente).
pub fn load(path: &Path) -> Vec<Checkpoint> {
    read_file(path).entries
}

/// Registra un checkpoint de una escritura correcta y devuelve su entrada.
pub fn record(
    log_path: &Path,
    session_id: &str,
    turn_id: &str,
    path: &str,
    existed: bool,
    before: &str,
    after: &str,
) -> Result<Checkpoint, String> {
    let mut file = read_file(log_path);
    let max_id = file.entries.iter().map(|entry| entry.id).max().unwrap_or(0);
    let id = file.next_id.max(max_id + 1);
    file.next_id = id + 1;
    let checkpoint = Checkpoint {
        id,
        session_id: session_id.to_string(),
        turn_id: turn_id.to_string(),
        path: normalize_path(path),
        existed,
        before: before.to_string(),
        after: after.to_string(),
        created_at: now_millis(),
    };
    file.entries.push(checkpoint.clone());
    if file.entries.len() > MAX_CHECKPOINTS {
        let excess = file.entries.len() - MAX_CHECKPOINTS;
        file.entries.drain(0..excess);
    }
    write_file(log_path, &file)?;
    Ok(checkpoint)
}

fn restore(root: &Path, checkpoint: &Checkpoint) -> Result<(), String> {
    let target = crate::tools::fs::validate_path(root, &checkpoint.path, false)
        .map_err(|error| error.message)?;
    if checkpoint.existed {
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        std::fs::write(&target, checkpoint.before.as_bytes()).map_err(|error| error.to_string())
    } else if target.exists() {
        std::fs::remove_file(&target).map_err(|error| error.to_string())
    } else {
        Ok(())
    }
}

/// Deshace el último checkpoint y lo elimina del registro.
pub fn revert_last(root: &Path, log_path: &Path) -> Result<Option<Checkpoint>, String> {
    let mut file = read_file(log_path);
    let Some(checkpoint) = file.entries.last().cloned() else {
        return Ok(None);
    };
    restore(root, &checkpoint)?;
    file.entries.retain(|entry| entry.id != checkpoint.id);
    write_file(log_path, &file)?;
    Ok(Some(checkpoint))
}

/// Deshace un checkpoint concreto por id y lo elimina del registro.
pub fn revert(root: &Path, log_path: &Path, id: u64) -> Result<Checkpoint, String> {
    let mut file = read_file(log_path);
    let Some(checkpoint) = file.entries.iter().find(|entry| entry.id == id).cloned() else {
        return Err(format!("no existe el checkpoint {id}"));
    };
    restore(root, &checkpoint)?;
    file.entries.retain(|entry| entry.id != checkpoint.id);
    write_file(log_path, &file)?;
    Ok(checkpoint)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kitsune-v2-checkpoint-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn deshace_edicion_y_creacion() {
        let root = temp_dir("root");
        let log = root.join("home").join("checkpoints.json");
        std::fs::write(root.join("nota.txt"), "uno\ndos\n").unwrap();
        let cp1 = record(
            &log,
            "s1",
            "t1",
            "nota.txt",
            true,
            "uno\ndos\n",
            "uno\nDOS\n",
        )
        .unwrap();
        std::fs::write(root.join("nota.txt"), "uno\nDOS\n").unwrap();
        let cp2 = record(&log, "s1", "t1", "nuevo.txt", false, "", "hola\n").unwrap();
        std::fs::write(root.join("nuevo.txt"), "hola\n").unwrap();
        assert_eq!(load(&log).len(), 2);
        assert_eq!(cp1.id + 1, cp2.id);

        let undone = revert_last(&root, &log).unwrap().unwrap();
        assert_eq!(undone.path, "nuevo.txt");
        assert!(!root.join("nuevo.txt").exists());

        let undone = revert(&root, &log, cp1.id).unwrap();
        assert_eq!(undone.path, "nota.txt");
        assert_eq!(
            std::fs::read_to_string(root.join("nota.txt")).unwrap(),
            "uno\ndos\n"
        );
        assert!(revert_last(&root, &log).unwrap().is_none());
        assert!(revert(&root, &log, 99).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rechaza_rutas_fuera_del_workspace() {
        let root = temp_dir("escape");
        let log = root.join("checkpoints.json");
        let file = CheckpointFile {
            next_id: 2,
            entries: vec![Checkpoint {
                id: 1,
                session_id: "s".into(),
                turn_id: "t".into(),
                path: "../fuera.txt".into(),
                existed: true,
                before: "mal".into(),
                after: "mal2".into(),
                created_at: String::new(),
            }],
        };
        write_file(&log, &file).unwrap();
        assert!(revert_last(&root, &log).is_err());
        assert_eq!(load(&log).len(), 1, "el registro no debe cambiar si falla");
        let _ = std::fs::remove_dir_all(&root);
    }
}
