use std::path::Path;

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Serialize, de::DeserializeOwned};
use thandy_action_core::{ActionDefinition, ValidationError};
use thiserror::Error;

const DATABASE_SCHEMA_VERSION: i64 = 1;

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
}

fn migrate(connection: &Connection) -> Result<(), StorageError> {
    let current_version: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if current_version > DATABASE_SCHEMA_VERSION {
        return Err(StorageError::DatabaseTooNew {
            found: current_version,
            supported: DATABASE_SCHEMA_VERSION,
        });
    }
    if current_version == 0 {
        let transaction = connection.unchecked_transaction()?;
        transaction.execute_batch(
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
             );
             PRAGMA user_version = 1;",
        )?;
        transaction.commit()?;
    }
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use thandy_action_core::ActionDefinition;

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
}
