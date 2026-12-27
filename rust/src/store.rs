//! Sandbox records in `SQLite`.

use std::fmt;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use rusqlite::types::{Assign, FromSql, FromSqlError, FromSqlResult, ToSql, ValueRef};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};

pub const MAX_SANDBOXES: u32 = 5;

const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS sandboxes(
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    state TEXT NOT NULL,
    reason TEXT NOT NULL DEFAULT '',
    created_at TEXT NOT NULL
)";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Starting,
    Running,
    Stopping,
    Failed,
}

impl State {
    fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Stopping => "stopping",
            Self::Failed => "failed",
        }
    }
}

impl ToSql for State {
    fn to_sql(&self, target: Assign<'_>) -> rusqlite::Result<()> {
        self.as_str().to_sql(target)
    }
}

impl FromSql for State {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        match value.as_str()? {
            "starting" => Ok(Self::Starting),
            "running" => Ok(Self::Running),
            "stopping" => Ok(Self::Stopping),
            "failed" => Ok(Self::Failed),
            _ => Err(FromSqlError::InvalidType),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sandbox {
    pub id: String,
    pub name: String,
    pub state: State,
    pub reason: String,
    pub created_at: String,
}

impl Sandbox {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get("id")?,
            name: row.get("name")?,
            state: row.get("state")?,
            reason: row.get("reason")?,
            created_at: row.get("created_at")?,
        })
    }
}

/// What happened when a delete asked to stop a sandbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BeginStop {
    Stopping,
    StillStarting,
    Missing,
}

#[derive(Debug)]
pub enum StoreError {
    Database(rusqlite::Error),
    /// The thread running the query panicked or was cancelled.
    Interrupted,
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Database(error) => write!(f, "database: {error}"),
            Self::Interrupted => write!(f, "database: a query was interrupted"),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<rusqlite::Error> for StoreError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Database(error)
    }
}

#[derive(Clone)]
pub struct Store {
    connection: Arc<Mutex<Connection>>,
}

impl Store {
    /// Opens the database file, creating it if needed.
    ///
    /// # Errors
    /// Fails if the file can't be opened or the table can't be created.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        Self::with_connection(Connection::open(path)?)
    }

    /// Opens an empty database in memory.
    ///
    /// # Errors
    /// Fails if the table can't be created.
    pub fn in_memory() -> Result<Self, StoreError> {
        Self::with_connection(Connection::open_in_memory()?)
    }

    fn with_connection(connection: Connection) -> Result<Self, StoreError> {
        connection.execute_batch(SCHEMA)?;
        Ok(Self {
            connection: Arc::new(Mutex::new(connection)),
        })
    }

    /// Runs a query on a thread that may block, so slow disks don't stall other requests.
    async fn run<T: Send + 'static>(
        &self,
        query: impl FnOnce(&mut Connection) -> rusqlite::Result<T> + Send + 'static,
    ) -> Result<T, StoreError> {
        let connection = Arc::clone(&self.connection);
        tokio::task::spawn_blocking(move || {
            query(&mut connection.lock().unwrap_or_else(PoisonError::into_inner))
        })
        .await
        .map_err(|_| StoreError::Interrupted)?
        .map_err(StoreError::Database)
    }

    /// Records a `starting` sandbox. Returns false when the limit is reached.
    /// The count is part of the insert, so two requests can't both take the last slot.
    ///
    /// # Errors
    /// Fails if the database does.
    pub async fn insert(
        &self,
        id: String,
        name: String,
        created_at: String,
    ) -> Result<bool, StoreError> {
        self.run(move |db| {
            let added = db.execute(
                "INSERT INTO sandboxes(id, name, state, created_at)
                 SELECT ?1, ?2, ?3, ?4 WHERE (SELECT count(*) FROM sandboxes) < ?5",
                params![id, name, State::Starting, created_at, MAX_SANDBOXES],
            )?;
            Ok(added == 1)
        })
        .await
    }

    /// Moves a sandbox out of `starting` and returns it. Returns `None` if it was in another state.
    ///
    /// # Errors
    /// Fails if the database does.
    pub async fn finish_start(
        &self,
        id: String,
        outcome: Result<(), String>,
    ) -> Result<Option<Sandbox>, StoreError> {
        let (state, reason) = match outcome {
            Ok(()) => (State::Running, String::new()),
            Err(reason) => (State::Failed, reason),
        };
        self.run(move |db| {
            db.query_row(
                "UPDATE sandboxes SET state = ?2, reason = ?3 WHERE id = ?1 AND state = ?4
                 RETURNING id, name, state, reason, created_at",
                params![id, state, reason, State::Starting],
                Sandbox::from_row,
            )
            .optional()
        })
        .await
    }

    /// Moves a sandbox to `stopping`, unless it's still starting: removing a record before its VM
    /// is up would lose track of the VM.
    ///
    /// # Errors
    /// Fails if the database does.
    pub async fn begin_stop(&self, id: String) -> Result<BeginStop, StoreError> {
        self.run(move |db| {
            let transaction = db.transaction()?;
            let state: Option<State> = transaction
                .query_row("SELECT state FROM sandboxes WHERE id = ?1", [&id], |row| {
                    row.get(0)
                })
                .optional()?;
            let answer = match state {
                None => BeginStop::Missing,
                Some(State::Starting) => BeginStop::StillStarting,
                Some(State::Running | State::Stopping | State::Failed) => {
                    transaction.execute(
                        "UPDATE sandboxes SET state = ?2, reason = '' WHERE id = ?1",
                        params![id, State::Stopping],
                    )?;
                    BeginStop::Stopping
                }
            };
            transaction.commit()?;
            Ok(answer)
        })
        .await
    }

    /// Keeps the reason a stop failed. The sandbox stays `stopping`, so deleting can be retried.
    ///
    /// # Errors
    /// Fails if the database does.
    pub async fn record_stop_failure(&self, id: String, reason: String) -> Result<(), StoreError> {
        self.run(move |db| {
            db.execute(
                "UPDATE sandboxes SET reason = ?2 WHERE id = ?1 AND state = ?3",
                params![id, reason, State::Stopping],
            )?;
            Ok(())
        })
        .await
    }

    /// Nothing can still be starting when the server starts, so this marks leftovers from a crash
    /// as failed. They can then be deleted, which also stops the VM if it did start.
    ///
    /// # Errors
    /// Fails if the database does.
    pub async fn recover_interrupted(&self) -> Result<(), StoreError> {
        self.run(|db| {
            db.execute(
                "UPDATE sandboxes SET state = ?1,
                 reason = 'the server stopped while this was starting' WHERE state = ?2",
                params![State::Failed, State::Starting],
            )?;
            Ok(())
        })
        .await
    }

    /// # Errors
    /// Fails if the database does.
    pub async fn get(&self, id: String) -> Result<Option<Sandbox>, StoreError> {
        self.run(move |db| {
            db.query_row(
                "SELECT id, name, state, reason, created_at FROM sandboxes WHERE id = ?1",
                [id],
                Sandbox::from_row,
            )
            .optional()
        })
        .await
    }

    /// Lists sandboxes, oldest first.
    ///
    /// # Errors
    /// Fails if the database does.
    pub async fn list(&self) -> Result<Vec<Sandbox>, StoreError> {
        self.run(|db| {
            db.prepare("SELECT id, name, state, reason, created_at FROM sandboxes ORDER BY rowid")?
                .query_map([], Sandbox::from_row)?
                .collect()
        })
        .await
    }

    /// Removes the record of a stopped sandbox. Does nothing in any other state.
    ///
    /// # Errors
    /// Fails if the database does.
    pub async fn remove(&self, id: String) -> Result<(), StoreError> {
        self.run(move |db| {
            db.execute(
                "DELETE FROM sandboxes WHERE id = ?1 AND state = ?2",
                params![id, State::Stopping],
            )?;
            Ok(())
        })
        .await
    }
}
