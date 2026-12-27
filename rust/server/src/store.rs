//! Sandbox records in `SQLite`.

use std::fmt;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use rusqlite::types::{Assign, FromSql, FromSqlError, FromSqlResult, ToSql, ValueRef};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};

use crate::sandboxes::Limits;

const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS sandboxes(
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    state TEXT NOT NULL,
    reason TEXT NOT NULL DEFAULT '',
    created_at TEXT NOT NULL
)";

/// Each step runs once. `user_version` counts the steps a database already has.
const MIGRATIONS: [&str; 1] = ["
    ALTER TABLE sandboxes ADD COLUMN expires_at TEXT NOT NULL DEFAULT '';
    ALTER TABLE sandboxes ADD COLUMN image TEXT NOT NULL DEFAULT 'default';
    ALTER TABLE sandboxes ADD COLUMN cpus INTEGER NOT NULL DEFAULT 1;
    ALTER TABLE sandboxes ADD COLUMN memory_mb INTEGER NOT NULL DEFAULT 512;
    ALTER TABLE sandboxes ADD COLUMN internet INTEGER NOT NULL DEFAULT 1;
"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Starting,
    Running,
    Stopping,
    Failed,
}

impl State {
    #[must_use]
    pub fn as_str(self) -> &'static str {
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
    /// When the sandbox is deleted. Empty means never.
    pub expires_at: String,
    pub image: String,
    pub cpus: u32,
    pub memory_mb: u32,
    pub internet: bool,
}

impl Sandbox {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get("id")?,
            name: row.get("name")?,
            state: row.get("state")?,
            reason: row.get("reason")?,
            created_at: row.get("created_at")?,
            expires_at: row.get("expires_at")?,
            image: row.get("image")?,
            cpus: row.get("cpus")?,
            memory_mb: row.get("memory_mb")?,
            internet: row.get("internet")?,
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

/// What happened when a create asked for a place on the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Insert {
    Added,
    TooMany,
    NoCpus,
    NoMemory,
}

/// What existing sandboxes were promised. Failed ones have no VM, so they only use a place.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Usage {
    pub sandboxes: u32,
    pub cpus: u32,
    pub memory_mb: u32,
}

impl Usage {
    fn query(db: &Connection) -> rusqlite::Result<Self> {
        db.query_row(
            "SELECT count(*), coalesce(sum(cpus) FILTER (WHERE state <> ?1), 0),
             coalesce(sum(memory_mb) FILTER (WHERE state <> ?1), 0) FROM sandboxes",
            [State::Failed],
            |row| {
                Ok(Self {
                    sandboxes: row.get(0)?,
                    cpus: row.get(1)?,
                    memory_mb: row.get(2)?,
                })
            },
        )
    }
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

    fn with_connection(mut connection: Connection) -> Result<Self, StoreError> {
        connection.execute_batch(SCHEMA)?;
        let done: u32 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        for (step, migration) in (1..).zip(MIGRATIONS).filter(|(step, _)| *step > done) {
            let transaction = connection.transaction()?;
            transaction.execute_batch(migration)?;
            transaction.pragma_update(None, "user_version", step)?;
            transaction.commit()?;
        }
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

    /// Records a sandbox if there is room for it. The check and the insert are one transaction, so two
    /// requests can't both take the last place.
    ///
    /// # Errors
    /// Fails if the database does.
    pub async fn insert(&self, new: Sandbox, limits: Limits) -> Result<Insert, StoreError> {
        self.run(move |db| {
            let transaction = db.transaction()?;
            let used = Usage::query(&transaction)?;
            if used.sandboxes >= limits.max_sandboxes {
                return Ok(Insert::TooMany);
            }
            if used.cpus.saturating_add(new.cpus) > limits.cpus {
                return Ok(Insert::NoCpus);
            }
            if used.memory_mb.saturating_add(new.memory_mb) > limits.memory_mb {
                return Ok(Insert::NoMemory);
            }
            transaction.execute(
                "INSERT INTO sandboxes(id, name, state, reason, created_at, expires_at, image, cpus,
                 memory_mb, internet) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    new.id,
                    new.name,
                    new.state,
                    new.reason,
                    new.created_at,
                    new.expires_at,
                    new.image,
                    new.cpus,
                    new.memory_mb,
                    new.internet
                ],
            )?;
            transaction.commit()?;
            Ok(Insert::Added)
        })
        .await
    }

    /// # Errors
    /// Fails if the database does.
    pub async fn usage(&self) -> Result<Usage, StoreError> {
        self.run(|db| Usage::query(db)).await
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
                 RETURNING *",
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

    /// Marks a sandbox as failed, unless it left the `from` state in the meantime.
    ///
    /// # Errors
    /// Fails if the database does.
    pub async fn fail(
        &self,
        id: String,
        from: State,
        reason: &'static str,
    ) -> Result<(), StoreError> {
        self.run(move |db| {
            db.execute(
                "UPDATE sandboxes SET state = ?3, reason = ?4 WHERE id = ?1 AND state = ?2",
                params![id, from, State::Failed, reason],
            )?;
            Ok(())
        })
        .await
    }

    /// Moves sandboxes that have expired to `stopping`. This is a single statement, so a sandbox that
    /// was just extended is never stopped.
    ///
    /// # Errors
    /// Fails if the database does.
    pub async fn stop_expired(&self, now: String) -> Result<(), StoreError> {
        self.run(move |db| {
            db.execute(
                "UPDATE sandboxes SET state = ?2, reason = ''
                 WHERE state IN (?3, ?4) AND expires_at <> '' AND expires_at <= ?1",
                params![now, State::Stopping, State::Running, State::Failed],
            )?;
            Ok(())
        })
        .await
    }

    /// Never makes a sandbox expire sooner. Returns `None` if it isn't running.
    ///
    /// # Errors
    /// Fails if the database does.
    pub async fn extend(
        &self,
        id: String,
        expires_at: String,
    ) -> Result<Option<Sandbox>, StoreError> {
        self.run(move |db| {
            db.query_row(
                "UPDATE sandboxes SET expires_at =
                 CASE WHEN expires_at = '' THEN '' ELSE max(expires_at, ?2) END
                 WHERE id = ?1 AND state = ?3 RETURNING *",
                params![id, expires_at, State::Running],
                Sandbox::from_row,
            )
            .optional()
        })
        .await
    }

    /// # Errors
    /// Fails if the database does.
    pub async fn get(&self, id: String) -> Result<Option<Sandbox>, StoreError> {
        self.run(move |db| {
            db.query_row(
                "SELECT * FROM sandboxes WHERE id = ?1",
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
            db.prepare("SELECT * FROM sandboxes ORDER BY rowid")?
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
