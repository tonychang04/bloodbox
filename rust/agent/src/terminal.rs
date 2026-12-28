//! A shell in a terminal, for people.

use std::io;
use std::os::fd::OwnedFd;
use std::path::Path;
use std::pin::pin;
use std::process::Stdio;

use rustix::fs::{Mode, OFlags, open};
use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
use rustix::termios::{Winsize, tcsetwinsize};
use tokio::fs::File;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::process::Command;
use tokio::time::timeout;

use crate::exec::{OUTPUT_GRACE, kill_all};
use crate::protocol::{Response, Size, TerminalFrame, write_message};

/// Runs a shell until it ends or the other side leaves.
///
/// # Errors
/// Fails if the terminal can't be made or the connection breaks.
pub(crate) async fn run<S>(mut stream: S, size: Size) -> io::Result<()>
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
    let code = {
        let mut showing = pin!(show(output, &mut to_client));
        tokio::select! {
        // This fails if the client left. It ends if nothing uses the terminal anymore.
        shown = &mut showing => match shown {
            Ok(()) => Some(child.wait().await?.code()),
            Err(_) => None,
        },
        status = child.wait() => {
            // Background jobs can keep the terminal open. Only wait for the shell's last words.
            let _ = timeout(OUTPUT_GRACE, &mut showing).await;
            Some(status?.code())
        }
        // The client left, or it sent something that makes no sense.
        _ = follow(from_client, input, &controller) => None,
        }
    };
    if let Some(id) = id {
        kill_all(id);
    }
    if let Some(code) = code {
        TerminalFrame::Exit(code).write(&mut to_client).await?;
    } else {
        child.wait().await?;
    }
    Ok(())
}

/// Sends what the terminal shows, until nothing uses the terminal anymore.
async fn show(mut output: File, client: &mut (impl AsyncWrite + Unpin)) -> io::Result<()> {
    let mut buffer = vec![0; 16 * 1024];
    // Linux reports an error, not the end, once the last program closed the terminal.
    while let Ok(count @ 1..) = output.read(&mut buffer).await {
        TerminalFrame::Data(buffer[..count].to_vec())
            .write(client)
            .await?;
    }
    Ok(())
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
