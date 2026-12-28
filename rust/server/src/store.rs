//! Sandbox records in `SQLite`.

use std::fmt;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use rusqlite::types::{Assign, FromSql, FromSqlError, FromSqlResult, ToSql, Type, ValueRef};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::outbound::Secret;
use crate::sandboxes::Limits;

const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS sandboxes(
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    state TEXT NOT NULL,
    reason TEXT NOT NULL DEFAULT '',
    created_at TEXT NOT NULL
)";

/// Each step runs once. `user_version` counts the steps a database already has.
/// The reasons of a failed sandbox that may be completely saved, which the next start of the server finds out.
pub(crate) const STOPPED_WHILE_PAUSING: &str = "the sandbox stopped while it was being paused";
pub(crate) const CRASHED_WHILE_PAUSING: &str = "the server stopped while this was being paused";

const MIGRATIONS: [&str; 5] = [
    "
    ALTER TABLE sandboxes ADD COLUMN expires_at TEXT NOT NULL DEFAULT '';
    ALTER TABLE sandboxes ADD COLUMN image TEXT NOT NULL DEFAULT 'default';
    ALTER TABLE sandboxes ADD COLUMN cpus INTEGER NOT NULL DEFAULT 1;
    ALTER TABLE sandboxes ADD COLUMN memory_mb INTEGER NOT NULL DEFAULT 512;
    ALTER TABLE sandboxes ADD COLUMN internet INTEGER NOT NULL DEFAULT 1;
    ",
    "
    CREATE TABLE snapshots(
        id TEXT PRIMARY KEY,
        name TEXT NOT NULL,
        created_at TEXT NOT NULL,
        image TEXT NOT NULL,
        cpus INTEGER NOT NULL,
        memory_mb INTEGER NOT NULL,
        internet INTEGER NOT NULL
    );
    ",
    "
    CREATE TABLE ports(
        token TEXT PRIMARY KEY,
        sandbox_id TEXT NOT NULL,
        port INTEGER NOT NULL,
        UNIQUE(sandbox_id, port)
    );
    ",
    "
    ALTER TABLE sandboxes ADD COLUMN allow_hosts TEXT NOT NULL DEFAULT '[]';
    ALTER TABLE sandboxes ADD COLUMN secrets TEXT NOT NULL DEFAULT '[]';
    ALTER TABLE snapshots ADD COLUMN allow_hosts TEXT NOT NULL DEFAULT '[]';
    ",
    "
    ALTER TABLE sandboxes ADD COLUMN pause_on_timeout INTEGER NOT NULL DEFAULT 0;
    ",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Starting,
    Running,
    /// Its memory and disk are being saved.
    Pausing,
    /// It only takes disk space. Resuming goes through `Starting`.
    Paused,
    Stopping,
    Failed,
}

impl State {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Pausing => "pausing",
            Self::Paused => "paused",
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
            "pausing" => Ok(Self::Pausing),
            "paused" => Ok(Self::Paused),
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
    /// When its time is up. Empty means never.
    pub expires_at: String,
    pub image: String,
    pub cpus: u32,
    pub memory_mb: u32,
    /// Whether everything on the internet can be reached.
    pub internet: bool,
    /// The only hosts that can be reached, if `internet` is off.
    #[serde(default)]
    pub allow_hosts: Vec<String>,
    /// The values are never sent to clients.
    #[serde(default)]
    pub secrets: Vec<Secret>,
    /// Whether it's paused instead of deleted when its time is up.
    #[serde(default)]
    pub pause_on_timeout: bool,
}

/// Lists are stored as JSON.
fn from_json<T: DeserializeOwned>(row: &Row<'_>, column: &str) -> rusqlite::Result<T> {
    let text: String = row.get(column)?;
    serde_json::from_str(&text)
        .map_err(|error| rusqlite::Error::FromSqlConversionFailure(0, Type::Text, error.into()))
}

fn to_json<T: Serialize>(value: &T) -> rusqlite::Result<String> {
    serde_json::to_string(value)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(error.into()))
}

/// Unlike the JSON for clients, this has the values.
fn secrets_to_json(secrets: &[Secret]) -> rusqlite::Result<String> {
    let all: Vec<_> = secrets
        .iter()
        .map(
            |Secret {
                 host,
                 header,
                 value,
             }| {
                serde_json::json!({ "host": host, "header": header, "value": value })
            },
        )
        .collect();
    to_json(&all)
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
            allow_hosts: from_json(row, "allow_hosts")?,
            secrets: from_json(row, "secrets")?,
            pause_on_timeout: row.get("pause_on_timeout")?,
        })
    }
}

/// A saved copy of a sandbox. New sandboxes can start from it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub id: String,
    pub name: String,
    pub created_at: String,
    pub image: String,
    pub cpus: u32,
    pub memory_mb: u32,
    pub internet: bool,
    #[serde(default)]
    pub allow_hosts: Vec<String>,
}

impl Snapshot {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get("id")?,
            name: row.get("name")?,
            created_at: row.get("created_at")?,
            image: row.get("image")?,
            cpus: row.get("cpus")?,
            memory_mb: row.get("memory_mb")?,
            internet: row.get("internet")?,
            allow_hosts: from_json(row, "allow_hosts")?,
        })
    }
}

/// A port of a sandbox that anyone with the token can open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Port {
    pub token: String,
    pub sandbox_id: String,
    pub port: u16,
}

impl Port {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            token: row.get("token")?,
            sandbox_id: row.get("sandbox_id")?,
            port: row.get("port")?,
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

/// What happened when a sandbox asked for a place on the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Insert {
    Added,
    TooMany,
    NoCpus,
    NoMemory,
}

/// What happened when a sandbox asked to be saved or resumed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Move {
    Moved,
    /// It's missing or in another state.
    WrongState,
    Full(Insert),
}

/// What existing sandboxes were promised. Failed ones have no VM, so they only use a place. Paused
/// ones only use disk space.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Usage {
    pub sandboxes: u32,
    pub cpus: u32,
    pub memory_mb: u32,
    /// Paused sandboxes and snapshots.
    pub saved: u32,
}

impl Usage {
    fn query(db: &Connection) -> rusqlite::Result<Self> {
        db.query_row(
            "SELECT count(*) FILTER (WHERE state <> ?2),
             coalesce(sum(cpus) FILTER (WHERE state NOT IN (?1, ?2)), 0),
             coalesce(sum(memory_mb) FILTER (WHERE state NOT IN (?1, ?2)), 0),
             count(*) FILTER (WHERE state IN (?2, ?3)) + (SELECT count(*) FROM snapshots)
             FROM sandboxes",
            [State::Failed, State::Paused, State::Pausing],
            |row| {
                Ok(Self {
                    sandboxes: row.get(0)?,
                    cpus: row.get(1)?,
                    memory_mb: row.get(2)?,
                    saved: row.get(3)?,
                })
            },
        )
    }

    /// Whether there is room for one more sandbox of this size.
    fn room(self, cpus: u32, memory_mb: u32, limits: &Limits) -> Insert {
        if self.sandboxes >= limits.max_sandboxes {
            Insert::TooMany
        } else if self.cpus.saturating_add(cpus) > limits.cpus {
            Insert::NoCpus
        } else if self.memory_mb.saturating_add(memory_mb) > limits.memory_mb {
            Insert::NoMemory
        } else {
            Insert::Added
        }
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

    /// Records all of these sandboxes, or none if there isn't room for all. The check and the insert are
    /// one transaction, so two requests can't both take the last place.
    ///
    /// # Errors
    /// Fails if the database does.
    pub async fn insert(&self, all: Vec<Sandbox>, limits: Limits) -> Result<Insert, StoreError> {
        self.run(move |db| {
            let transaction = db.transaction()?;
            for new in all {
                let room = Usage::query(&transaction)?.room(new.cpus, new.memory_mb, &limits);
                if room != Insert::Added {
                    return Ok(room);
                }
                transaction.execute(
                "INSERT INTO sandboxes(id, name, state, reason, created_at, expires_at, image, cpus,
                 memory_mb, internet, allow_hosts, secrets, pause_on_timeout)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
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
                    new.internet,
                        to_json(&new.allow_hosts)?,
                        secrets_to_json(&new.secrets)?,
                    new.pause_on_timeout
                ],
            )?;
            }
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
                Some(_) => {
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

    /// Moves a running sandbox to `pausing`, if there is room for one more saved sandbox. With `over_at`, only
    /// if its time was up then, so an extension at the last moment counts.
    ///
    /// # Errors
    /// Fails if the database does.
    pub async fn begin_pause(
        &self,
        id: String,
        max_saved: u32,
        over_at: Option<String>,
    ) -> Result<Move, StoreError> {
        self.run(move |db| {
            let transaction = db.transaction()?;
            let changed = transaction.execute(
                "UPDATE sandboxes SET state = ?2 WHERE id = ?1 AND state = ?3
                 AND (?4 IS NULL OR expires_at <> '' AND expires_at <= ?4)",
                params![id, State::Pausing, State::Running, over_at],
            )?;
            if changed == 0 {
                return Ok(Move::WrongState);
            }
            // This already counts the sandbox itself.
            if Usage::query(&transaction)?.saved > max_saved {
                return Ok(Move::Full(Insert::TooMany));
            }
            transaction.commit()?;
            Ok(Move::Moved)
        })
        .await
    }

    /// Moves a paused sandbox to `starting`, if there is room for it again.
    ///
    /// # Errors
    /// Fails if the database does.
    pub async fn begin_resume(
        &self,
        id: String,
        expires_at: String,
        limits: Limits,
    ) -> Result<Move, StoreError> {
        self.run(move |db| {
            let transaction = db.transaction()?;
            let size: Option<(u32, u32)> = transaction
                .query_row(
                    "SELECT cpus, memory_mb FROM sandboxes WHERE id = ?1 AND state = ?2",
                    params![id, State::Paused],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let Some((cpus, memory_mb)) = size else {
                return Ok(Move::WrongState);
            };
            let room = Usage::query(&transaction)?.room(cpus, memory_mb, &limits);
            if room != Insert::Added {
                return Ok(Move::Full(room));
            }
            transaction.execute(
                "UPDATE sandboxes SET state = ?2, expires_at = ?3, reason = '' WHERE id = ?1",
                params![id, State::Starting, expires_at],
            )?;
            transaction.commit()?;
            Ok(Move::Moved)
        })
        .await
    }

    /// Marks a sandbox as paused, unless it left the `from` state in the meantime. A paused sandbox
    /// doesn't expire.
    ///
    /// # Errors
    /// Fails if the database does.
    pub async fn finish_pause(
        &self,
        id: String,
        from: State,
        reason: String,
    ) -> Result<Option<Sandbox>, StoreError> {
        self.run(move |db| {
            db.query_row(
                "UPDATE sandboxes SET state = ?3, reason = ?4, expires_at = ''
                 WHERE id = ?1 AND state = ?2 RETURNING *",
                params![id, from, State::Paused, reason],
                Sandbox::from_row,
            )
            .optional()
        })
        .await
    }

    /// Goes back to `running` after a pause that didn't work.
    ///
    /// # Errors
    /// Fails if the database does.
    pub async fn cancel_pause(&self, id: String) -> Result<(), StoreError> {
        self.run(move |db| {
            db.execute(
                "UPDATE sandboxes SET state = ?3 WHERE id = ?1 AND state = ?2",
                params![id, State::Pausing, State::Running],
            )?;
            Ok(())
        })
        .await
    }

    /// Records a snapshot, or returns false if there are too many.
    ///
    /// # Errors
    /// Fails if the database does.
    pub async fn insert_snapshot(&self, new: Snapshot, max_saved: u32) -> Result<bool, StoreError> {
        self.run(move |db| {
            let transaction = db.transaction()?;
            if Usage::query(&transaction)?.saved >= max_saved {
                return Ok(false);
            }
            transaction.execute(
                "INSERT INTO snapshots(id, name, created_at, image, cpus, memory_mb, internet, allow_hosts)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    new.id,
                    new.name,
                    new.created_at,
                    new.image,
                    new.cpus,
                    new.memory_mb,
                    new.internet,
                    to_json(&new.allow_hosts)?
                ],
            )?;
            transaction.commit()?;
            Ok(true)
        })
        .await
    }

    /// # Errors
    /// Fails if the database does.
    pub async fn snapshot(&self, id: String) -> Result<Option<Snapshot>, StoreError> {
        self.run(move |db| {
            db.query_row(
                "SELECT * FROM snapshots WHERE id = ?1",
                [id],
                Snapshot::from_row,
            )
            .optional()
        })
        .await
    }

    /// Lists snapshots, oldest first.
    ///
    /// # Errors
    /// Fails if the database does.
    pub async fn snapshots(&self) -> Result<Vec<Snapshot>, StoreError> {
        self.run(|db| {
            db.prepare("SELECT * FROM snapshots ORDER BY rowid")?
                .query_map([], Snapshot::from_row)?
                .collect()
        })
        .await
    }

    /// # Errors
    /// Fails if the database does.
    pub async fn remove_snapshot(&self, id: String) -> Result<(), StoreError> {
        self.run(move |db| {
            db.execute("DELETE FROM snapshots WHERE id = ?1", [id])?;
            Ok(())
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
                 WHERE (state = ?3 AND NOT pause_on_timeout OR state = ?4 AND NOT (pause_on_timeout AND reason IN (?5, ?6)))
                 AND expires_at <> '' AND expires_at <= ?1",
                params![
                    now,
                    State::Stopping,
                    State::Running,
                    State::Failed,
                    STOPPED_WHILE_PAUSING,
                    CRASHED_WHILE_PAUSING
                ],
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

    /// Records a link to a port and returns it, or the one that already exists. Returns `None` if the
    /// sandbox is gone.
    ///
    /// # Errors
    /// Fails if the database does.
    pub async fn share_port(&self, new: Port) -> Result<Option<Port>, StoreError> {
        self.run(move |db| {
            let transaction = db.transaction()?;
            transaction.execute(
                "INSERT INTO ports(token, sandbox_id, port) SELECT ?1, id, ?3 FROM sandboxes
                 WHERE id = ?2 ON CONFLICT(sandbox_id, port) DO NOTHING",
                params![new.token, new.sandbox_id, new.port],
            )?;
            let shared = transaction
                .query_row(
                    "SELECT * FROM ports WHERE sandbox_id = ?1 AND port = ?2",
                    params![new.sandbox_id, new.port],
                    Port::from_row,
                )
                .optional()?;
            transaction.commit()?;
            Ok(shared)
        })
        .await
    }

    /// # Errors
    /// Fails if the database does.
    pub async fn find_port(&self, token: String) -> Result<Option<Port>, StoreError> {
        self.run(move |db| {
            db.query_row(
                "SELECT * FROM ports WHERE token = ?1",
                [token],
                Port::from_row,
            )
            .optional()
        })
        .await
    }

    /// Lists the shared ports of a sandbox, lowest first.
    ///
    /// # Errors
    /// Fails if the database does.
    pub async fn ports(&self, sandbox_id: String) -> Result<Vec<Port>, StoreError> {
        self.run(move |db| {
            db.prepare("SELECT * FROM ports WHERE sandbox_id = ?1 ORDER BY port")?
                .query_map([sandbox_id], Port::from_row)?
                .collect()
        })
        .await
    }

    /// # Errors
    /// Fails if the database does.
    pub async fn unshare_port(&self, sandbox_id: String, port: u16) -> Result<(), StoreError> {
        self.run(move |db| {
            db.execute(
                "DELETE FROM ports WHERE sandbox_id = ?1 AND port = ?2",
                params![sandbox_id, port],
            )?;
            Ok(())
        })
        .await
    }

    /// Removes the record of a stopped sandbox and its links. Does nothing in any other state.
    ///
    /// # Errors
    /// Fails if the database does.
    pub async fn remove(&self, id: String) -> Result<(), StoreError> {
        self.run(move |db| {
            let transaction = db.transaction()?;
            let removed = transaction.execute(
                "DELETE FROM sandboxes WHERE id = ?1 AND state = ?2",
                params![id, State::Stopping],
            )?;
            if removed == 1 {
                transaction.execute("DELETE FROM ports WHERE sandbox_id = ?1", [&id])?;
            }
            transaction.commit()
        })
        .await
    }
}
