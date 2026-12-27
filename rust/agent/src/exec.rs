//! Runs commands.

use std::io;
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use rustix::process::{Pid, Signal, kill_process_group};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::time::{sleep, timeout};

use crate::protocol::{Command, MAX_OUTPUT_BYTES, Reply, Response};

/// How long to wait for more output after the command exits. A background process it started may
/// hold the pipes open forever.
const OUTPUT_GRACE: Duration = Duration::from_millis(250);

pub async fn run(command: Command) -> io::Result<Reply> {
    let mut process = tokio::process::Command::new("/bin/sh");
    process
        .arg("-c")
        .arg(&command.command)
        .envs(&command.env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    if let Some(cwd) = &command.cwd {
        process.current_dir(cwd);
    }
    let mut child = process.spawn()?;
    let group = child
        .id()
        .and_then(|id| i32::try_from(id).ok())
        .and_then(Pid::from_raw);
    let stdout = Output::default();
    let stderr = Output::default();
    let reading = [
        child
            .stdout
            .take()
            .map(|pipe| tokio::spawn(collect(pipe, stdout.clone()))),
        child
            .stderr
            .take()
            .map(|pipe| tokio::spawn(collect(pipe, stderr.clone()))),
    ];

    let limit = Duration::from_secs(command.timeout_seconds.into());
    let (exit_code, timed_out) = if let Ok(status) = timeout(limit, child.wait()).await {
        (status?.code(), false)
    } else {
        if let Some(group) = group {
            // It may have exited just now, so failing is fine.
            let _ = kill_process_group(group, Signal::KILL);
        }
        child.wait().await?;
        (None, true)
    };

    let grace = sleep(OUTPUT_GRACE);
    tokio::pin!(grace);
    for reader in reading.into_iter().flatten() {
        let stop = reader.abort_handle();
        tokio::select! {
            _ = reader => {}
            () = &mut grace => stop.abort(),
        }
    }

    let (mut body, stdout_cut) = stdout.take();
    let stdout_bytes = body.len();
    let (errors, stderr_cut) = stderr.take();
    body.extend(errors);
    Ok(Reply {
        response: Response::Exec {
            exit_code,
            timed_out,
            truncated: stdout_cut || stderr_cut,
            stdout_bytes,
        },
        body,
    })
}

#[derive(Clone, Default)]
struct Output(Arc<Mutex<(Vec<u8>, bool)>>);

impl Output {
    fn push(&self, bytes: &[u8]) {
        let mut output = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let room = MAX_OUTPUT_BYTES - output.0.len();
        output.0.extend_from_slice(&bytes[..bytes.len().min(room)]);
        output.1 |= bytes.len() > room;
    }

    fn take(&self) -> (Vec<u8>, bool) {
        std::mem::take(&mut self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

/// Keeps reading after the limit, so the command never blocks on a full pipe.
async fn collect(mut pipe: impl AsyncRead + Unpin, output: Output) {
    let mut buffer = [0; 8192];
    while let Ok(count @ 1..) = pipe.read(&mut buffer).await {
        output.push(&buffer[..count]);
    }
}
