//! A shell in a terminal, for people.

use std::collections::BTreeMap;
use std::io;
use std::os::fd::OwnedFd;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use rustix::fs::{Mode, OFlags, open};
use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
use rustix::termios::{Winsize, tcsetwinsize};
use tokio::fs::File;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::time::{Instant, sleep};

use crate::exec::{OUTPUT_GRACE, kill_all};
use crate::protocol::{Response, Size, TerminalFrame, write_message};

/// Runs a shell until it ends or the other side leaves.
///
/// # Errors
/// Fails if the terminal can't be made or the connection breaks.
pub(crate) async fn run<S>(
    mut stream: S,
    size: Size,
    env: &BTreeMap<String, String>,
) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let controller = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY)?;
    grantpt(&controller)?;
    unlockpt(&controller)?;
    let path = ptsname(&controller, Vec::new())?;
    let shell_side = open(path, OFlags::RDWR | OFlags::NOCTTY, Mode::empty())?;
    resize(&controller, size)?;

    let shell = if Path::new("/bin/bash").exists() {
        "/bin/bash"
    } else {
        "/bin/sh"
    };
    // `setsid --ctty` makes this the shell's own terminal, so Ctrl-C and job control work.
    let mut child = Command::new("setsid")
        .args(["--ctty", "--wait", shell, "-i"])
        .envs(env)
        .env("TERM", "xterm-256color")
        .stdin(Stdio::from(shell_side.try_clone()?))
        .stdout(Stdio::from(shell_side.try_clone()?))
        .stderr(Stdio::from(shell_side))
        .kill_on_drop(true)
        .spawn()?;
    let id = child.id();
    write_message(&mut stream, &Response::Started, &[]).await?;

    let output = File::from_std(controller.try_clone()?.into());
    let input = File::from_std(controller.try_clone()?.into());
    let (from_client, mut to_client) = tokio::io::split(stream);
    let code = tokio::select! {
        shown = show(output, &mut to_client, &mut child) => Some(shown),
        // The client left, or it sent something that makes no sense.
        _ = follow(from_client, input, &controller) => None,
    };
    if let Some(id) = id {
        kill_all(id);
    }
    if let Some(code) = code {
        TerminalFrame::Exit(code?).write(&mut to_client).await?;
    } else {
        child.wait().await?;
    }
    Ok(())
}

/// Sends what the terminal shows, until the shell has ended. Returns its exit code.
async fn show(
    mut output: File,
    client: &mut (impl AsyncWrite + Unpin),
    shell: &mut Child,
) -> io::Result<Option<i32>> {
    let mut buffer = vec![0; 16 * 1024];
    let mut ended = None;
    // Background jobs can keep the terminal open, so this only waits a moment for the shell's last words.
    let last_words = sleep(Duration::MAX);
    tokio::pin!(last_words);
    loop {
        // A frame is only written outside of this, so it's never cut off in the middle.
        let count = tokio::select! {
            count = output.read(&mut buffer) => count,
            status = shell.wait(), if ended.is_none() => {
                ended = Some(status?.code());
                last_words.as_mut().reset(Instant::now() + OUTPUT_GRACE);
                continue;
            }
            () = &mut last_words => break,
        };
        // Linux reports an error, not the end, once the last program closed the terminal.
        let Ok(count @ 1..) = count else { break };
        TerminalFrame::Data(buffer[..count].to_vec())
            .write(client)
            .await?;
    }
    match ended {
        Some(code) => Ok(code),
        None => Ok(shell.wait().await?.code()),
    }
}

/// Passes on what the client types.
async fn follow(
    mut client: impl AsyncRead + Unpin,
    mut input: File,
    controller: &OwnedFd,
) -> io::Result<()> {
    loop {
        match TerminalFrame::read(&mut client).await? {
            TerminalFrame::Data(bytes) => {
                input.write_all(&bytes).await?;
                input.flush().await?;
            }
            TerminalFrame::Resize(size) => resize(controller, size)?,
            TerminalFrame::Exit(_) => return Ok(()),
        }
    }
}

fn resize(controller: &OwnedFd, size: Size) -> io::Result<()> {
    let size = Winsize {
        ws_col: size.cols.max(1),
        ws_row: size.rows.max(1),
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    Ok(tcsetwinsize(controller, size)?)
}
