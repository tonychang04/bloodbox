//! Programs that keep running after the request that started them.

use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use rustix::process::{Pid, test_kill_process_group};
use tokio::io::AsyncReadExt;
use tokio::net::unix::pipe::Receiver;
use tokio::process::Child;
use tokio::sync::watch;
use tokio::time::{Instant, sleep, timeout, timeout_at};

use crate::exec::{OUTPUT_GRACE, kill_all, shell};
use crate::protocol::{Command, MAX_OUTPUT_BYTES, Process, Reply, Response};

/// How many can run at once. As many finished ones are remembered.
const MAX_PROCESSES: usize = 32;
const CHECK_GROUP: Duration = Duration::from_millis(100);
/// The most output in one answer.
const MAX_READ_BYTES: usize = 256 * 1024;

/// All programs of this sandbox, oldest first.
#[derive(Clone, Default)]
pub struct Background(Arc<Mutex<Table>>);

#[derive(Default)]
struct Table {
    last_id: u32,
    all: BTreeMap<u32, Arc<Program>>,
}

struct Program {
    command: String,
    pid: Option<u32>,
    kept: Mutex<Kept>,
    /// Tells readers that there is something new.
    changed: watch::Sender<()>,
}

#[derive(Default)]
struct Kept {
    /// The newest output.
    output: Vec<u8>,
    /// How much older output was dropped.
    dropped: u64,
    ended: Option<Ended>,
}

/// The exit code, or `None` if it was killed.
#[derive(Clone, Copy)]
struct Ended(Option<i32>);

impl Program {
    fn kept(&self) -> MutexGuard<'_, Kept> {
        self.kept.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn describe(&self, id: u32) -> Process {
        let ended = self.kept().ended;
        Process {
            id,
            command: self.command.clone(),
            running: ended.is_none(),
            exit_code: ended.and_then(|Ended(code)| code),
        }
    }

    /// Keeps the newest output, so a program can print forever.
    fn push(&self, bytes: &[u8]) {
        {
            let mut kept = self.kept();
            kept.output.extend_from_slice(bytes);
            // Dropping a lot at once is much faster than a little every time.
            if kept.output.len() > 2 * MAX_OUTPUT_BYTES {
                let extra = kept.output.len() - MAX_OUTPUT_BYTES;
                kept.output.drain(..extra);
                kept.dropped += extra as u64;
            }
        }
        self.changed.send_replace(());
    }

    /// Returns `None` if there is nothing new yet.
    fn read(&self, id: u32, offset: u64) -> Option<Reply> {
        let process = self.describe(id);
        let kept = self.kept();
        let offset = offset.max(kept.dropped);
        let skip = usize::try_from(offset - kept.dropped).unwrap_or(usize::MAX);
        let new = kept.output.get(skip..).unwrap_or_default();
        if new.is_empty() && process.running {
            return None;
        }
        Some(Reply {
            response: Response::ProcessOutput { process, offset },
            body: new[..new.len().min(MAX_READ_BYTES)].to_vec(),
        })
    }

    async fn collect(self: Arc<Self>, mut pipe: Receiver) {
        let mut buffer = [0; 8192];
        while let Ok(count @ 1..) = pipe.read(&mut buffer).await {
            self.push(&buffer[..count]);
        }
    }

    /// A program runs as long as anything in its process group does. Some only start a worker and exit.
    async fn watch(self: Arc<Self>, mut child: Child, output: Receiver) {
        let reader = tokio::spawn(self.clone().collect(output));
        let group = child
            .id()
            .and_then(|id| Pid::from_raw(i32::try_from(id).ok()?));
        let code = child.wait().await.ok().and_then(|status| status.code());
        while group.is_some_and(|group| test_kill_process_group(group).is_ok()) {
            sleep(CHECK_GROUP).await;
        }
        // Something that left the group may hold the pipe open forever.
        let stop = reader.abort_handle();
        if timeout(OUTPUT_GRACE, reader).await.is_err() {
            stop.abort();
        }
        self.kept().ended = Some(Ended(code));
        self.changed.send_replace(());
    }
}

impl Background {
    fn table(&self) -> MutexGuard<'_, Table> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn find(&self, id: u32) -> io::Result<Arc<Program>> {
        let found = self.table().all.get(&id).cloned();
        found.ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no such process"))
    }

    pub(crate) fn start(&self, command: &Command) -> io::Result<Reply> {
        let mut table = self.table();
        let ended: Vec<u32> = table
            .all
            .iter()
            .filter(|(_, program)| program.kept().ended.is_some())
            .map(|(id, _)| *id)
            .collect();
        if table.all.len() - ended.len() >= MAX_PROCESSES {
            let message = format!("only {MAX_PROCESSES} background processes can run at once");
            return Err(io::Error::new(io::ErrorKind::InvalidInput, message));
        }
        let forget = (ended.len() + 1).saturating_sub(MAX_PROCESSES);
        for id in ended.iter().take(forget) {
            table.all.remove(id);
        }

        // One pipe for both keeps the order in which they were written.
        let (output, stdout) = io::pipe()?;
        let stderr = stdout.try_clone()?;
        let output = Receiver::from_owned_fd(output.into())?;
        let child = shell(command).stdout(stdout).stderr(stderr).spawn()?;
        let program = Arc::new(Program {
            command: command.command.clone(),
            pid: child.id(),
            kept: Mutex::default(),
            changed: watch::Sender::new(()),
        });
        tokio::spawn(program.clone().watch(child, output));
        table.last_id += 1;
        let id = table.last_id;
        let process = program.describe(id);
        table.all.insert(id, program);
        Ok(Response::Process(process).into())
    }

    pub(crate) fn list(&self) -> Reply {
        let table = self.table();
        let all = table.all.iter().map(|(id, program)| program.describe(*id));
        Response::Processes { all: all.collect() }.into()
    }

    pub(crate) async fn read(&self, id: u32, offset: u64, wait_ms: u32) -> io::Result<Reply> {
        let program = self.find(id)?;
        let deadline = Instant::now() + Duration::from_millis(wait_ms.into());
        // Subscribing before looking means that nothing can be missed in between.
        let mut changed = program.changed.subscribe();
        loop {
            changed.borrow_and_update();
            if let Some(reply) = program.read(id, offset) {
                return Ok(reply);
            }
            if timeout_at(deadline, changed.changed()).await.is_err() {
                let process = program.describe(id);
                return Ok(Response::ProcessOutput { process, offset }.into());
            }
        }
    }

    /// Returns when the program has ended.
    pub(crate) async fn stop(&self, id: u32) -> io::Result<Reply> {
        let program = self.find(id)?;
        let mut changed = program.changed.subscribe();
        // An ended program's process ID may already belong to another one.
        while program.kept().ended.is_none() {
            if let Some(pid) = program.pid {
                kill_all(pid);
            }
            let _ = timeout_at(Instant::now() + OUTPUT_GRACE, changed.changed()).await;
        }
        Ok(Response::Process(program.describe(id)).into())
    }
}
