//! Memoria persistente en SQLite (WAL + FTS5), estilo Hermes.
//!
//! Guarda sesiones, mensajes, uso/costes y memoria curada por ámbito. Los
//! tests siempre usan un directorio temporal vía `Paths::from_home`.

use std::path::PathBuf;

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::{Paths, TodoItem};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryPaths {
    pub home: PathBuf,
    pub db_path: PathBuf,
    pub audit_path: PathBuf,
    pub shims_dir: PathBuf,
}

impl MemoryPaths {
    pub fn from_paths(paths: &Paths) -> Self {
        Self {
            home: paths.home.clone(),
            db_path: paths.db_path(),
            audit_path: paths.audit_path(),
            shims_dir: paths.shims_dir(),
        }
    }

    pub fn from_env() -> Self {
        Self::from_paths(&Paths::from_env())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRow {
    pub id: String,
    pub title: String,
    pub model: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredMessage {
    pub id: i64,
    pub session_id: String,
    pub role: String,
    pub content: String,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryEntry {
    pub id: i64,
    pub scope: String,
    pub text: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreError {
    Io(String),
    Sql(String),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoreError::Io(msg) | StoreError::Sql(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for StoreError {}

/// Almacén SQLite de Kitsune V2.
pub struct Store {
    conn: Connection,
}

impl Store {
    pub fn open(path: &std::path::Path) -> Result<Self, StoreError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| StoreError::Io(e.to_string()))?;
        }
        let conn = Connection::open(path).map_err(sql_err)?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA foreign_keys=ON;
             CREATE TABLE IF NOT EXISTS sessions (
                 id TEXT PRIMARY KEY,
                 title TEXT NOT NULL,
                 model TEXT NOT NULL,
                 created_at TEXT NOT NULL DEFAULT (datetime('now')),
                 updated_at TEXT NOT NULL DEFAULT (datetime('now'))
             );
             CREATE TABLE IF NOT EXISTS messages (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                 role TEXT NOT NULL,
                 content TEXT NOT NULL,
                 created_at TEXT NOT NULL DEFAULT (datetime('now'))
             );
             CREATE TABLE IF NOT EXISTS usage (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 ts TEXT NOT NULL DEFAULT (datetime('now')),
                 session_id TEXT NOT NULL,
                 provider TEXT NOT NULL,
                 model TEXT NOT NULL,
                 input_tokens INTEGER NOT NULL DEFAULT 0,
                 output_tokens INTEGER NOT NULL DEFAULT 0,
                 cost_usd REAL NOT NULL DEFAULT 0,
                 estimated INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE IF NOT EXISTS memories (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 scope TEXT NOT NULL,
                 text TEXT NOT NULL,
                 updated_at TEXT NOT NULL DEFAULT (datetime('now'))
             );
             CREATE TABLE IF NOT EXISTS pod_runs (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 session_id TEXT NOT NULL,
                 objective TEXT NOT NULL,
                 level INTEGER NOT NULL,
                 plan_json TEXT NOT NULL,
                 checks_json TEXT NOT NULL,
                 passed INTEGER NOT NULL DEFAULT 0,
                 created_at TEXT NOT NULL DEFAULT (datetime('now'))
             );
             CREATE TABLE IF NOT EXISTS learning_log (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 action TEXT NOT NULL,
                 detail TEXT NOT NULL,
                 created_at TEXT NOT NULL DEFAULT (datetime('now'))
             );
             CREATE TABLE IF NOT EXISTS session_todos (
                 session_id TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
                 items_json TEXT NOT NULL,
                 updated_at TEXT NOT NULL DEFAULT (datetime('now'))
             );
             CREATE INDEX IF NOT EXISTS idx_messages_session ON messages(session_id);",
        )
        .map_err(sql_err)?;
        Ok(Self { conn })
    }

    pub fn create_session(&self, id: &str, title: &str, model: &str) -> Result<(), StoreError> {
        self.conn
            .execute(
                "INSERT OR REPLACE INTO sessions(id,title,model,updated_at) VALUES (?1,?2,?3,datetime('now'))",
                params![id, title, model],
            )
            .map_err(sql_err)?;
        Ok(())
    }

    pub fn list_sessions(&self) -> Result<Vec<SessionRow>, StoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT id,title,model,created_at,updated_at FROM sessions ORDER BY updated_at DESC")
            .map_err(sql_err)?;
        let rows = stmt
            .query_map([], |row| {
                Ok(SessionRow {
                    id: row.get(0)?,
                    title: row.get(1)?,
                    model: row.get(2)?,
                    created_at: row.get(3)?,
                    updated_at: row.get(4)?,
                })
            })
            .map_err(sql_err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(sql_err)
    }

    pub fn append_message(
        &self,
        session_id: &str,
        role: &str,
        content: &str,
    ) -> Result<i64, StoreError> {
        self.conn
            .execute(
                "INSERT INTO messages(session_id,role,content) VALUES (?1,?2,?3)",
                params![session_id, role, content],
            )
            .map_err(sql_err)?;
        self.conn
            .execute(
                "UPDATE sessions SET updated_at=datetime('now') WHERE id=?1",
                params![session_id],
            )
            .map_err(sql_err)?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn list_messages(&self, session_id: &str) -> Result<Vec<StoredMessage>, StoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT id,session_id,role,content,created_at FROM messages WHERE session_id=?1 ORDER BY id")
            .map_err(sql_err)?;
        let rows = stmt
            .query_map(params![session_id], |row| {
                Ok(StoredMessage {
                    id: row.get(0)?,
                    session_id: row.get(1)?,
                    role: row.get(2)?,
                    content: row.get(3)?,
                    created_at: row.get(4)?,
                })
            })
            .map_err(sql_err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(sql_err)
    }

    /// Renombra una sesión existente. Devuelve `false` si el id no existe.
    pub fn rename_session(&self, id: &str, title: &str) -> Result<bool, StoreError> {
        let changed = self
            .conn
            .execute(
                "UPDATE sessions SET title=?2, updated_at=datetime('now') WHERE id=?1",
                params![id, title],
            )
            .map_err(sql_err)?;
        Ok(changed > 0)
    }

    /// Borra una sesión y sus datos asociados (mensajes, uso, planes).
    pub fn delete_session(&self, id: &str) -> Result<bool, StoreError> {
        let existing: Option<String> = self
            .conn
            .query_row("SELECT id FROM sessions WHERE id=?1", params![id], |row| {
                row.get(0)
            })
            .optional()
            .map_err(sql_err)?;
        if existing.is_none() {
            return Ok(false);
        }
        for sql in [
            "DELETE FROM messages WHERE session_id=?1",
            "DELETE FROM session_todos WHERE session_id=?1",
            "DELETE FROM usage WHERE session_id=?1",
            "DELETE FROM pod_runs WHERE session_id=?1",
            "DELETE FROM sessions WHERE id=?1",
        ] {
            self.conn.execute(sql, params![id]).map_err(sql_err)?;
        }
        Ok(true)
    }

    /// Duplica una sesión (metadatos, mensajes y plan) con un id nuevo.
    pub fn fork_session(
        &self,
        source: &str,
        new_id: &str,
        title: &str,
    ) -> Result<bool, StoreError> {
        let model: Option<String> = self
            .conn
            .query_row(
                "SELECT model FROM sessions WHERE id=?1",
                params![source],
                |row| row.get(0),
            )
            .optional()
            .map_err(sql_err)?;
        let Some(model) = model else {
            return Ok(false);
        };
        self.create_session(new_id, title, &model)?;
        self.conn
            .execute(
                "INSERT INTO messages(session_id, role, content, created_at)
                 SELECT ?1, role, content, created_at FROM messages WHERE session_id=?2 ORDER BY id",
                params![new_id, source],
            )
            .map_err(sql_err)?;
        self.conn
            .execute(
                "INSERT OR REPLACE INTO session_todos(session_id, items_json, updated_at)
                 SELECT ?1, items_json, updated_at FROM session_todos WHERE session_id=?2",
                params![new_id, source],
            )
            .map_err(sql_err)?;
        Ok(true)
    }

    /// Guarda el plan de tareas (`todo`) de una sesión.
    pub fn save_todos(&self, session_id: &str, items: &[TodoItem]) -> Result<(), StoreError> {
        let json =
            serde_json::to_string(items).map_err(|error| StoreError::Sql(error.to_string()))?;
        self.conn
            .execute(
                "INSERT INTO session_todos(session_id, items_json, updated_at)
                 VALUES (?1, ?2, datetime('now'))
                 ON CONFLICT(session_id) DO UPDATE SET
                     items_json=excluded.items_json,
                     updated_at=datetime('now')",
                params![session_id, json],
            )
            .map_err(sql_err)?;
        Ok(())
    }

    /// Carga el último plan de tareas guardado para una sesión.
    pub fn load_todos(&self, session_id: &str) -> Result<Vec<TodoItem>, StoreError> {
        let raw: Option<String> = self
            .conn
            .query_row(
                "SELECT items_json FROM session_todos WHERE session_id=?1",
                params![session_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(sql_err)?;
        let Some(text) = raw else {
            return Ok(Vec::new());
        };
        serde_json::from_str::<Vec<TodoItem>>(&text)
            .map_err(|error| StoreError::Sql(format!("plan de tareas inválido: {error}")))
    }

    pub fn record_usage(
        &self,
        session_id: &str,
        provider: &str,
        model: &str,
        input_tokens: u64,
        output_tokens: u64,
        cost_usd: f64,
    ) -> Result<(), StoreError> {
        self.conn
            .execute(
                "INSERT INTO usage(session_id,provider,model,input_tokens,output_tokens,cost_usd) VALUES (?1,?2,?3,?4,?5,?6)",
                params![session_id, provider, model, input_tokens as i64, output_tokens as i64, cost_usd],
            )
            .map_err(sql_err)?;
        Ok(())
    }

    pub fn total_cost(&self) -> Result<(u64, u64, f64), StoreError> {
        self.conn
            .query_row(
                "SELECT COALESCE(SUM(input_tokens),0), COALESCE(SUM(output_tokens),0), COALESCE(SUM(cost_usd),0) FROM usage",
                [],
                |row| Ok((row.get::<_, i64>(0)? as u64, row.get::<_, i64>(1)? as u64, row.get::<_, f64>(2)?)),
            )
            .map_err(sql_err)
    }

    pub fn add_memory(&self, scope: &str, text: &str) -> Result<i64, StoreError> {
        self.conn
            .execute(
                "INSERT INTO memories(scope,text) VALUES (?1,?2)",
                params![scope, text],
            )
            .map_err(sql_err)?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Añade un recuerdo evitando duplicados normalizados (espacios y
    /// mayúsculas): si ya existe uno equivalente en el mismo ámbito actualiza
    /// su texto y fecha en lugar de insertar otra copia. Devuelve `(id, creado)`.
    pub fn add_or_update_memory(&self, scope: &str, text: &str) -> Result<(i64, bool), StoreError> {
        let normalized = normalize_memory_text(text);
        if !normalized.is_empty() {
            if let Some(existing) = self
                .list_memories(Some(scope))?
                .into_iter()
                .find(|entry| normalize_memory_text(&entry.text) == normalized)
            {
                self.update_memory(existing.id, text)?;
                return Ok((existing.id, false));
            }
        }
        let id = self.add_memory(scope, text)?;
        Ok((id, true))
    }

    pub fn list_memories(&self, scope: Option<&str>) -> Result<Vec<MemoryEntry>, StoreError> {
        let (sql, filter) = match scope {
            Some(scope) => (
                "SELECT id,scope,text,updated_at FROM memories WHERE scope=?1 ORDER BY id",
                Some(scope),
            ),
            None => (
                "SELECT id,scope,text,updated_at FROM memories ORDER BY id",
                None,
            ),
        };
        let mut stmt = self.conn.prepare(sql).map_err(sql_err)?;
        let map_row = |row: &rusqlite::Row<'_>| {
            Ok(MemoryEntry {
                id: row.get(0)?,
                scope: row.get(1)?,
                text: row.get(2)?,
                updated_at: row.get(3)?,
            })
        };
        let rows = if let Some(scope) = filter {
            stmt.query_map(params![scope], map_row)
                .map_err(sql_err)?
                .collect::<Result<Vec<_>, _>>()
        } else {
            stmt.query_map([], map_row)
                .map_err(sql_err)?
                .collect::<Result<Vec<_>, _>>()
        };
        rows.map_err(sql_err)
    }

    pub fn forget_memory(&self, id: i64) -> Result<bool, StoreError> {
        let changed = self
            .conn
            .execute("DELETE FROM memories WHERE id=?1", params![id])
            .map_err(sql_err)?;
        Ok(changed > 0)
    }

    pub fn memory_count(&self) -> Result<u64, StoreError> {
        let count: Option<i64> = self
            .conn
            .query_row("SELECT COUNT(*) FROM memories", [], |row| row.get(0))
            .optional()
            .map_err(sql_err)?;
        Ok(count.unwrap_or(0) as u64)
    }

    /// Edita el texto de un recuerdo existente.
    pub fn update_memory(&self, id: i64, text: &str) -> Result<bool, StoreError> {
        let changed = self
            .conn
            .execute(
                "UPDATE memories SET text=?2, updated_at=datetime('now') WHERE id=?1",
                params![id, text],
            )
            .map_err(sql_err)?;
        Ok(changed > 0)
    }

    /// Registra una ejecución POD (plan + resultados de checks).
    pub fn record_pod_run(
        &self,
        session_id: &str,
        objective: &str,
        level: u8,
        plan_json: &str,
        checks_json: &str,
        passed: bool,
    ) -> Result<i64, StoreError> {
        self.conn
            .execute(
                "INSERT INTO pod_runs(session_id,objective,level,plan_json,checks_json,passed) VALUES (?1,?2,?3,?4,?5,?6)",
                params![session_id, objective, level as i64, plan_json, checks_json, if passed { 1 } else { 0 }],
            )
            .map_err(sql_err)?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Lista las últimas ejecuciones POD (más recientes primero).
    pub fn list_pod_runs(&self, limit: usize) -> Result<Vec<PodRunRow>, StoreError> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id,session_id,objective,level,plan_json,checks_json,passed,created_at \
                 FROM pod_runs ORDER BY id DESC LIMIT ?1",
            )
            .map_err(sql_err)?;
        let rows = stmt
            .query_map(params![limit as i64], |row| {
                let passed: i64 = row.get(6)?;
                Ok(PodRunRow {
                    id: row.get(0)?,
                    session_id: row.get(1)?,
                    objective: row.get(2)?,
                    level: row.get::<_, i64>(3)? as u8,
                    plan_json: row.get(4)?,
                    checks_json: row.get(5)?,
                    passed: passed != 0,
                    created_at: row.get(7)?,
                })
            })
            .map_err(sql_err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(sql_err)
    }

    /// Añade una entrada al registro de aprendizaje/curación.
    pub fn add_learning_event(&self, action: &str, detail: &str) -> Result<i64, StoreError> {
        self.conn
            .execute(
                "INSERT INTO learning_log(action,detail) VALUES (?1,?2)",
                params![action, detail],
            )
            .map_err(sql_err)?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Lista las últimas entradas del registro de aprendizaje.
    pub fn list_learning_events(&self, limit: usize) -> Result<Vec<LearningEventRow>, StoreError> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id,action,detail,created_at FROM learning_log ORDER BY id DESC LIMIT ?1",
            )
            .map_err(sql_err)?;
        let rows = stmt
            .query_map(params![limit as i64], |row| {
                Ok(LearningEventRow {
                    id: row.get(0)?,
                    action: row.get(1)?,
                    detail: row.get(2)?,
                    created_at: row.get(3)?,
                })
            })
            .map_err(sql_err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(sql_err)
    }
}

/// Normaliza un recuerdo para comparar duplicados (espacios y mayúsculas).
pub fn normalize_memory_text(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Fila de `pod_runs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PodRunRow {
    pub id: i64,
    pub session_id: String,
    pub objective: String,
    pub level: u8,
    pub plan_json: String,
    pub checks_json: String,
    pub passed: bool,
    pub created_at: String,
}

/// Fila de `learning_log`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LearningEventRow {
    pub id: i64,
    pub action: String,
    pub detail: String,
    pub created_at: String,
}

fn sql_err(error: rusqlite::Error) -> StoreError {
    StoreError::Sql(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store(tag: &str) -> (Store, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "kitsune-v2-store-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let paths = Paths::from_home(&dir);
        let store = Store::open(&paths.db_path()).unwrap();
        (store, dir)
    }

    #[test]
    fn sesiones_mensajes_uso_y_memoria() {
        let (store, dir) = temp_store("crud");
        store.create_session("s1", "Primera", "echo").unwrap();
        store.append_message("s1", "user", "hola").unwrap();
        store
            .append_message("s1", "assistant", "eco: hola")
            .unwrap();
        let sessions = store.list_sessions().unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].title, "Primera");
        let messages = store.list_messages("s1").unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[1].content, "eco: hola");

        store
            .record_usage("s1", "local", "echo", 10, 20, 0.25)
            .unwrap();
        assert_eq!(store.total_cost().unwrap(), (10, 20, 0.25));

        let id = store.add_memory("proyecto", "usar Slint").unwrap();
        assert_eq!(store.memory_count().unwrap(), 1);
        assert_eq!(
            store.list_memories(Some("proyecto")).unwrap()[0].text,
            "usar Slint"
        );
        assert!(store.forget_memory(id).unwrap());
        assert_eq!(store.memory_count().unwrap(), 0);
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn add_or_update_memory_deduplica_por_ambito() {
        let (store, dir) = temp_store("dedupe");
        let (id1, created1) = store
            .add_or_update_memory("proyecto", "Usar Slint 1.19")
            .unwrap();
        assert!(created1);
        let (id2, created2) = store
            .add_or_update_memory("proyecto", "usar   slint 1.19")
            .unwrap();
        assert!(!created2);
        assert_eq!(id1, id2);
        assert_eq!(store.memory_count().unwrap(), 1);
        assert_eq!(
            store.list_memories(Some("proyecto")).unwrap()[0].text,
            "usar   slint 1.19"
        );
        // El mismo texto en otro ámbito es un recuerdo distinto.
        let (id_global, created_global) = store
            .add_or_update_memory("global", "Usar Slint 1.19")
            .unwrap();
        assert!(created_global);
        assert_ne!(id_global, id1);
        assert_eq!(store.memory_count().unwrap(), 2);
        let (id3, created3) = store
            .add_or_update_memory("proyecto", "Preferir Blood")
            .unwrap();
        assert!(created3);
        assert_ne!(id3, id1);
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn persiste_entre_aperturas() {
        let (store, dir) = temp_store("persist");
        let db = dir.join("kitsune.db");
        store.create_session("s1", "Demo", "echo").unwrap();
        drop(store);
        let reopened = Store::open(&db).unwrap();
        assert_eq!(reopened.list_sessions().unwrap().len(), 1);
        drop(reopened);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sesiones_renombrar_borrar_fork_y_plan() {
        let (store, dir) = temp_store("manage");
        store.create_session("s1", "Original", "echo").unwrap();
        store.append_message("s1", "user", "hola").unwrap();
        store
            .append_message("s1", "assistant", "respuesta")
            .unwrap();
        store
            .save_todos(
                "s1",
                &[
                    TodoItem::new("uno", crate::TodoStatus::Completed),
                    TodoItem::new("dos", crate::TodoStatus::InProgress),
                ],
            )
            .unwrap();
        assert_eq!(store.load_todos("s1").unwrap().len(), 2);

        assert!(store.rename_session("s1", "Renombrada").unwrap());
        assert!(!store.rename_session("no-existe", "x").unwrap());
        assert_eq!(store.list_sessions().unwrap()[0].title, "Renombrada");

        assert!(store.fork_session("s1", "s2", "Copia").unwrap());
        assert!(!store.fork_session("no-existe", "s3", "x").unwrap());
        assert_eq!(store.list_messages("s2").unwrap().len(), 2);
        assert_eq!(store.load_todos("s2").unwrap().len(), 2);
        store
            .conn
            .execute(
                "UPDATE session_todos SET items_json='no-json' WHERE session_id='s2'",
                [],
            )
            .unwrap();
        assert!(store.load_todos("s2").is_err());

        assert!(store.delete_session("s1").unwrap());
        assert!(!store.delete_session("s1").unwrap());
        assert!(store.list_messages("s1").unwrap().is_empty());
        assert!(store.load_todos("s1").unwrap().is_empty());
        assert_eq!(store.list_sessions().unwrap().len(), 1);
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pod_runs_aprendizaje_y_edicion_de_memoria() {
        let (store, dir) = temp_store("pod");
        let id = store
            .record_pod_run(
                "s1",
                "arregla login",
                1,
                "[]",
                "[{\"check\":\"test\"}]",
                true,
            )
            .unwrap();
        assert!(id > 0);
        let runs = store.list_pod_runs(5).unwrap();
        assert_eq!(runs.len(), 1);
        assert!(runs[0].passed);
        assert_eq!(runs[0].objective, "arregla login");
        store.add_learning_event("curacion", "2 recuerdos").unwrap();
        let events = store.list_learning_events(5).unwrap();
        assert_eq!(events[0].action, "curacion");
        let mid = store.add_memory("proyecto", "viejo").unwrap();
        assert!(store.update_memory(mid, "nuevo").unwrap());
        assert_eq!(store.list_memories(None).unwrap()[0].text, "nuevo");
        assert!(!store.update_memory(9999, "x").unwrap());
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
