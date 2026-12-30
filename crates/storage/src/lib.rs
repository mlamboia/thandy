use std::path::Path;

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use thandy_action_core::{ActionDefinition, ValidationError};
use thiserror::Error;

/// Each entry upgrades the database by exactly one version. Never edit an entry
/// that has shipped: append a new migration instead.
const MIGRATIONS: &[&str] = &[
    // v1
    "CREATE TABLE actions (
         id TEXT PRIMARY KEY NOT NULL,
         name TEXT NOT NULL,
         enabled INTEGER NOT NULL CHECK (enabled IN (0, 1)),
         document TEXT NOT NULL,
         updated_at INTEGER NOT NULL
     );
     CREATE TABLE settings (
         key TEXT PRIMARY KEY NOT NULL,
         value TEXT NOT NULL
     );",
    // v2
    "CREATE TABLE executions (
         id TEXT PRIMARY KEY NOT NULL,
         action_id TEXT NOT NULL,
         action_name TEXT NOT NULL,
         request_summary TEXT NOT NULL DEFAULT '',
         state TEXT NOT NULL,
         status INTEGER,
         started_at INTEGER NOT NULL,
         duration_ms INTEGER NOT NULL,
         response_bytes INTEGER NOT NULL DEFAULT 0,
         error TEXT
     );
     CREATE INDEX executions_started_at ON executions (started_at DESC);
     CREATE INDEX executions_action_id ON executions (action_id);",
    // v3
    "CREATE TABLE mcp_sessions (
         id TEXT PRIMARY KEY NOT NULL,
         token_hash TEXT NOT NULL UNIQUE,
         label TEXT NOT NULL DEFAULT '',
         client_name TEXT NOT NULL DEFAULT '',
         transport TEXT NOT NULL DEFAULT '',
         scopes TEXT NOT NULL,
         created_at INTEGER NOT NULL,
         last_call_at INTEGER,
         revoked_at INTEGER
     );
     CREATE INDEX mcp_sessions_token_hash ON mcp_sessions (token_hash);
     CREATE TABLE mcp_audit (
         id INTEGER PRIMARY KEY AUTOINCREMENT,
         session_id TEXT NOT NULL,
         tool TEXT NOT NULL,
         target TEXT NOT NULL DEFAULT '',
         timestamp INTEGER NOT NULL
     );
     CREATE INDEX mcp_audit_timestamp ON mcp_audit (timestamp DESC, id DESC);
     CREATE INDEX mcp_audit_session ON mcp_audit (session_id);
     CREATE TRIGGER mcp_audit_no_update BEFORE UPDATE ON mcp_audit
     BEGIN SELECT RAISE(ABORT, 'mcp_audit is append-only'); END;
     CREATE TRIGGER mcp_audit_no_delete BEFORE DELETE ON mcp_audit
     BEGIN SELECT RAISE(ABORT, 'mcp_audit is append-only'); END;",
];

const DATABASE_SCHEMA_VERSION: i64 = MIGRATIONS.len() as i64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionRecord {
    pub id: String,
    pub action_id: String,
    pub action_name: String,
    #[serde(default)]
    pub request_summary: String,
    pub state: String,
    pub status: Option<u16>,
    pub started_at: i64,
    pub duration_ms: i64,
    pub response_bytes: i64,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpSessionRecord {
    pub id: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub client_name: String,
    #[serde(default)]
    pub transport: String,
    pub scopes: Vec<String>,
    pub created_at: i64,
    #[serde(default)]
    pub last_call_at: Option<i64>,
    #[serde(default)]
    pub revoked_at: Option<i64>,
}

impl McpSessionRecord {
    pub fn is_active(&self) -> bool {
        self.revoked_at.is_none()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpAuditRecord {
    pub id: i64,
    pub session_id: String,
    pub tool: String,
    #[serde(default)]
    pub target: String,
    pub timestamp: i64,
}

pub struct Storage {
    connection: Connection,
}

impl Storage {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StorageError> {
        let connection = Connection::open(path)?;
        Self::from_connection(connection)
    }

    pub fn in_memory() -> Result<Self, StorageError> {
        Self::from_connection(Connection::open_in_memory()?)
    }

    fn from_connection(connection: Connection) -> Result<Self, StorageError> {
        connection.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA journal_mode = WAL;
             PRAGMA busy_timeout = 3000;",
        )?;
        migrate(&connection)?;
        Ok(Self { connection })
    }

    pub fn schema_version(&self) -> Result<i64, StorageError> {
        Ok(self
            .connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))?)
    }

    pub fn save_action(&mut self, action: &ActionDefinition) -> Result<(), StorageError> {
        action.validate()?;
        let document = serde_json::to_string(action)?;
        self.connection.execute(
            "INSERT INTO actions (id, name, enabled, document, updated_at)
             VALUES (?1, ?2, ?3, ?4, unixepoch())
             ON CONFLICT(id) DO UPDATE SET
                 name = excluded.name,
                 enabled = excluded.enabled,
                 document = excluded.document,
                 updated_at = excluded.updated_at",
            params![action.id.to_string(), action.name, action.enabled, document],
        )?;
        Ok(())
    }

    pub fn list_actions(&self) -> Result<Vec<ActionDefinition>, StorageError> {
        let mut statement = self
            .connection
            .prepare("SELECT document FROM actions ORDER BY name COLLATE NOCASE, id")?;
        let documents = statement.query_map([], |row| row.get::<_, String>(0))?;
        let mut actions = Vec::new();
        for document in documents {
            actions.push(serde_json::from_str(&document?)?);
        }
        Ok(actions)
    }

    pub fn delete_action(&mut self, id: &str) -> Result<bool, StorageError> {
        Ok(self
            .connection
            .execute("DELETE FROM actions WHERE id = ?1", [id])?
            > 0)
    }

    pub fn set_setting<T: Serialize>(&mut self, key: &str, value: &T) -> Result<(), StorageError> {
        let encoded = serde_json::to_string(value)?;
        self.connection.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, encoded],
        )?;
        Ok(())
    }

    pub fn get_setting<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>, StorageError> {
        let encoded = self
            .connection
            .query_row("SELECT value FROM settings WHERE key = ?1", [key], |row| {
                row.get::<_, String>(0)
            })
            .optional()?;
        encoded
            .map(|value| serde_json::from_str(&value).map_err(StorageError::from))
            .transpose()
    }

    pub fn record_execution(&mut self, record: &ExecutionRecord) -> Result<(), StorageError> {
        self.connection.execute(
            "INSERT INTO executions (
                 id, action_id, action_name, request_summary, state, status,
                 started_at, duration_ms, response_bytes, error
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(id) DO UPDATE SET
                 state = excluded.state,
                 status = excluded.status,
                 duration_ms = excluded.duration_ms,
                 response_bytes = excluded.response_bytes,
                 error = excluded.error",
            params![
                record.id,
                record.action_id,
                record.action_name,
                record.request_summary,
                record.state,
                record.status,
                record.started_at,
                record.duration_ms,
                record.response_bytes,
                record.error,
            ],
        )?;
        Ok(())
    }

    pub fn get_execution(&self, id: &str) -> Result<Option<ExecutionRecord>, StorageError> {
        Ok(self
            .connection
            .query_row(
                "SELECT id, action_id, action_name, request_summary, state, status,
                        started_at, duration_ms, response_bytes, error
                 FROM executions WHERE id = ?1",
                [id],
                |row| {
                    Ok(ExecutionRecord {
                        id: row.get(0)?,
                        action_id: row.get(1)?,
                        action_name: row.get(2)?,
                        request_summary: row.get(3)?,
                        state: row.get(4)?,
                        status: row.get(5)?,
                        started_at: row.get(6)?,
                        duration_ms: row.get(7)?,
                        response_bytes: row.get(8)?,
                        error: row.get(9)?,
                    })
                },
            )
            .optional()?)
    }

    pub fn list_executions(&self, limit: usize) -> Result<Vec<ExecutionRecord>, StorageError> {
        let limit = limit.clamp(1, 5_000) as i64;
        let mut statement = self.connection.prepare(
            "SELECT id, action_id, action_name, request_summary, state, status,
                    started_at, duration_ms, response_bytes, error
             FROM executions
             ORDER BY started_at DESC, rowid DESC
             LIMIT ?1",
        )?;
        let rows = statement.query_map([limit], |row| {
            Ok(ExecutionRecord {
                id: row.get(0)?,
                action_id: row.get(1)?,
                action_name: row.get(2)?,
                request_summary: row.get(3)?,
                state: row.get(4)?,
                status: row.get(5)?,
                started_at: row.get(6)?,
                duration_ms: row.get(7)?,
                response_bytes: row.get(8)?,
                error: row.get(9)?,
            })
        })?;
        let mut records = Vec::new();
        for record in rows {
            records.push(record?);
        }
        Ok(records)
    }

    pub fn clear_executions(&mut self) -> Result<usize, StorageError> {
        Ok(self.connection.execute("DELETE FROM executions", [])?)
    }

    /// Keeps the most recent `keep` records and returns how many were removed.
    pub fn prune_executions(&mut self, keep: usize) -> Result<usize, StorageError> {
        let keep = keep.max(1) as i64;
        Ok(self.connection.execute(
            "DELETE FROM executions
             WHERE id NOT IN (
                 SELECT id FROM executions ORDER BY started_at DESC, rowid DESC LIMIT ?1
             )",
            [keep],
        )?)
    }

    pub fn create_mcp_session(
        &mut self,
        session: &McpSessionRecord,
        token_hash: &str,
    ) -> Result<(), StorageError> {
        self.connection.execute(
            "INSERT INTO mcp_sessions (
                 id, token_hash, label, client_name, transport, scopes,
                 created_at, last_call_at, revoked_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                session.id,
                token_hash,
                session.label,
                session.client_name,
                session.transport,
                serde_json::to_string(&session.scopes)?,
                session.created_at,
                session.last_call_at,
                session.revoked_at,
            ],
        )?;
        Ok(())
    }

    pub fn find_mcp_session_by_token_hash(
        &self,
        token_hash: &str,
    ) -> Result<Option<McpSessionRecord>, StorageError> {
        Ok(self
            .connection
            .query_row(
                "SELECT id, label, client_name, transport, scopes, created_at,
                        last_call_at, revoked_at
                 FROM mcp_sessions WHERE token_hash = ?1",
                [token_hash],
                parse_mcp_session,
            )
            .optional()?
            .transpose()?)
    }

    pub fn get_mcp_session(&self, id: &str) -> Result<Option<McpSessionRecord>, StorageError> {
        Ok(self
            .connection
            .query_row(
                "SELECT id, label, client_name, transport, scopes, created_at,
                        last_call_at, revoked_at
                 FROM mcp_sessions WHERE id = ?1",
                [id],
                parse_mcp_session,
            )
            .optional()?
            .transpose()?)
    }

    pub fn list_mcp_sessions(
        &self,
        include_revoked: bool,
    ) -> Result<Vec<McpSessionRecord>, StorageError> {
        let query = if include_revoked {
            "SELECT id, label, client_name, transport, scopes, created_at,
                    last_call_at, revoked_at
             FROM mcp_sessions ORDER BY created_at DESC, rowid DESC"
        } else {
            "SELECT id, label, client_name, transport, scopes, created_at,
                    last_call_at, revoked_at
             FROM mcp_sessions WHERE revoked_at IS NULL
             ORDER BY created_at DESC, rowid DESC"
        };
        let mut statement = self.connection.prepare(query)?;
        let rows = statement.query_map([], parse_mcp_session)?;
        let mut sessions = Vec::new();
        for row in rows {
            sessions.push(row??);
        }
        Ok(sessions)
    }

    pub fn touch_mcp_session(&mut self, id: &str, timestamp: i64) -> Result<bool, StorageError> {
        Ok(self.connection.execute(
            "UPDATE mcp_sessions SET last_call_at = ?2
             WHERE id = ?1 AND revoked_at IS NULL",
            params![id, timestamp],
        )? > 0)
    }

    pub fn revoke_mcp_session(&mut self, id: &str, timestamp: i64) -> Result<bool, StorageError> {
        Ok(self.connection.execute(
            "UPDATE mcp_sessions SET revoked_at = ?2
             WHERE id = ?1 AND revoked_at IS NULL",
            params![id, timestamp],
        )? > 0)
    }

    pub fn record_mcp_audit(
        &mut self,
        session_id: &str,
        tool: &str,
        target: &str,
        timestamp: i64,
    ) -> Result<(), StorageError> {
        self.connection.execute(
            "INSERT INTO mcp_audit (session_id, tool, target, timestamp)
             VALUES (?1, ?2, ?3, ?4)",
            params![session_id, tool, target, timestamp],
        )?;
        Ok(())
    }

    pub fn list_mcp_audit(&self, limit: usize) -> Result<Vec<McpAuditRecord>, StorageError> {
        let limit = limit.clamp(1, 10_000) as i64;
        let mut statement = self.connection.prepare(
            "SELECT id, session_id, tool, target, timestamp
             FROM mcp_audit ORDER BY timestamp DESC, id DESC LIMIT ?1",
        )?;
        let rows = statement.query_map([limit], |row| {
            Ok(McpAuditRecord {
                id: row.get(0)?,
                session_id: row.get(1)?,
                tool: row.get(2)?,
                target: row.get(3)?,
                timestamp: row.get(4)?,
            })
        })?;
        let mut records = Vec::new();
        for row in rows {
            records.push(row?);
        }
        Ok(records)
    }

    /// Creates a consistent SQLite backup without modifying the live database.
    /// The destination must not exist yet.
    pub fn backup_to(&self, path: impl AsRef<Path>) -> Result<(), StorageError> {
        let path = path.as_ref();
        if path.exists() {
            return Err(StorageError::BackupExists(path.to_path_buf()));
        }
        self.connection
            .execute("VACUUM INTO ?1", [path.to_string_lossy().as_ref()])?;
        Ok(())
    }
}

fn parse_mcp_session(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<Result<McpSessionRecord, serde_json::Error>> {
    let scopes: String = row.get(4)?;
    Ok(
        serde_json::from_str(&scopes).map(|scopes| McpSessionRecord {
            id: row.get_unwrap(0),
            label: row.get_unwrap(1),
            client_name: row.get_unwrap(2),
            transport: row.get_unwrap(3),
            scopes,
            created_at: row.get_unwrap(5),
            last_call_at: row.get_unwrap(6),
            revoked_at: row.get_unwrap(7),
        }),
    )
}

fn migrate(connection: &Connection) -> Result<(), StorageError> {
    let current_version: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if current_version > DATABASE_SCHEMA_VERSION {
        return Err(StorageError::DatabaseTooNew {
            found: current_version,
            supported: DATABASE_SCHEMA_VERSION,
        });
    }
    if current_version == DATABASE_SCHEMA_VERSION {
        return Ok(());
    }

    let transaction = connection.unchecked_transaction()?;
    for version in current_version..DATABASE_SCHEMA_VERSION {
        transaction.execute_batch(MIGRATIONS[version as usize])?;
        transaction.pragma_update(None, "user_version", version + 1)?;
    }
    transaction.commit()?;
    Ok(())
}

#[derive(Debug, Error)]
pub enum StorageError {
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Validation(#[from] ValidationError),
    #[error("database schema version {found} is newer than supported version {supported}")]
    DatabaseTooNew { found: i64, supported: i64 },
    #[error("backup destination already exists: {0}")]
    BackupExists(std::path::PathBuf),
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;
    use thandy_action_core::ActionDefinition;

    fn unique_temp_path(name: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        std::env::temp_dir().join(format!("thandy-storage-{name}-{nanos}.sqlite3"))
    }

    fn record(index: usize) -> ExecutionRecord {
        ExecutionRecord {
            id: format!("execution-{index}"),
            action_id: "action-1".to_owned(),
            action_name: "Summarize".to_owned(),
            request_summary: "POST https://example.test".to_owned(),
            state: "COMPLETED".to_owned(),
            status: Some(200),
            started_at: 1_700_000_000 + index as i64,
            duration_ms: 42,
            response_bytes: 12,
            error: None,
        }
    }

    #[test]
    fn actions_persist_and_update_by_id() {
        let mut storage = Storage::in_memory().expect("open in-memory storage");
        let mut action = ActionDefinition::new("Summarize");
        storage.save_action(&action).expect("save action");

        action.description = "Summarize clipboard text".to_owned();
        storage.save_action(&action).expect("update action");

        let actions = storage.list_actions().expect("list actions");
        assert_eq!(actions, vec![action]);
    }

    #[test]
    fn settings_are_typed_json_values() {
        let mut storage = Storage::in_memory().expect("open in-memory storage");
        storage
            .set_setting("clipboard.limit", &40_u32)
            .expect("save setting");

        let value = storage
            .get_setting::<u32>("clipboard.limit")
            .expect("read setting");
        assert_eq!(value, Some(40));
    }

    #[test]
    fn executions_are_ordered_pruned_and_cleared() {
        let mut storage = Storage::in_memory().expect("open storage");
        assert_eq!(storage.schema_version().expect("version"), 3);
        for index in 0..5 {
            storage.record_execution(&record(index)).expect("record");
        }
        let records = storage.list_executions(3).expect("list");
        assert_eq!(records.len(), 3);
        assert_eq!(records[0].id, "execution-4");

        assert_eq!(storage.prune_executions(2).expect("prune"), 3);
        assert_eq!(storage.list_executions(10).expect("list").len(), 2);
        assert_eq!(storage.clear_executions().expect("clear"), 2);
        assert!(storage.list_executions(10).expect("list").is_empty());
    }

    #[test]
    fn version_one_databases_upgrade_without_losing_settings() {
        let path = unique_temp_path("migration");
        {
            let connection = Connection::open(&path).expect("create v1 database");
            connection
                .execute_batch(
                    "CREATE TABLE actions (
                         id TEXT PRIMARY KEY NOT NULL,
                         name TEXT NOT NULL,
                         enabled INTEGER NOT NULL,
                         document TEXT NOT NULL,
                         updated_at INTEGER NOT NULL
                     );
                     CREATE TABLE settings (
                         key TEXT PRIMARY KEY NOT NULL,
                         value TEXT NOT NULL
                     );
                     INSERT INTO settings (key, value) VALUES ('legacy', '\"kept\"');
                     PRAGMA user_version = 1;",
                )
                .expect("seed v1 schema");
        }

        let storage = Storage::open(&path).expect("migrate database");
        assert_eq!(storage.schema_version().expect("version"), 3);
        assert_eq!(
            storage
                .get_setting::<String>("legacy")
                .expect("read legacy setting"),
            Some("kept".to_owned())
        );
        assert!(storage.list_executions(10).expect("new table").is_empty());

        drop(storage);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("sqlite3-wal"));
        let _ = std::fs::remove_file(path.with_extension("sqlite3-shm"));
    }

    #[test]
    fn mcp_sessions_and_audit_are_persisted_with_append_only_audit() {
        let mut storage = Storage::in_memory().expect("open storage");
        let session = McpSessionRecord {
            id: "session-1".to_owned(),
            label: "Read only".to_owned(),
            client_name: "test-client".to_owned(),
            transport: "stdio".to_owned(),
            scopes: vec!["read".to_owned()],
            created_at: 100,
            last_call_at: None,
            revoked_at: None,
        };
        storage
            .create_mcp_session(&session, "hash-1")
            .expect("create session");
        assert_eq!(
            storage
                .find_mcp_session_by_token_hash("hash-1")
                .expect("lookup"),
            Some(session.clone())
        );
        assert!(storage.touch_mcp_session("session-1", 120).expect("touch"));
        storage
            .record_mcp_audit("session-1", "workspace.list", "", 121)
            .expect("audit");
        let audit = storage.list_mcp_audit(10).expect("list audit");
        assert_eq!(audit.len(), 1);
        assert_eq!(audit[0].tool, "workspace.list");

        let connection = &storage.connection;
        assert!(
            connection
                .execute("UPDATE mcp_audit SET tool = 'tampered'", [])
                .is_err()
        );
        assert!(connection.execute("DELETE FROM mcp_audit", []).is_err());

        assert!(
            storage
                .revoke_mcp_session("session-1", 130)
                .expect("revoke")
        );
        let listed = storage.list_mcp_sessions(false).expect("active");
        assert!(listed.is_empty());
        let all = storage.list_mcp_sessions(true).expect("all");
        assert_eq!(all[0].revoked_at, Some(130));
        assert_eq!(all[0].last_call_at, Some(120));
        assert!(!storage.touch_mcp_session("session-1", 140).expect("touch"));
    }

    #[test]
    fn backups_are_created_once_and_remain_readable() {
        let mut storage = Storage::in_memory().expect("open storage");
        storage.record_execution(&record(1)).expect("record");
        let backup = unique_temp_path("backup");
        storage.backup_to(&backup).expect("backup");
        assert!(backup.exists());
        assert!(matches!(
            storage.backup_to(&backup),
            Err(StorageError::BackupExists(_))
        ));

        let restored = Storage::open(&backup).expect("open backup");
        assert_eq!(restored.list_executions(10).expect("read backup").len(), 1);
        drop(restored);
        drop(storage);
        let _ = std::fs::remove_file(&backup);
    }
}
