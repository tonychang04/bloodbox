//! Gives a restored microVM the right time and address. This part runs as root.

use std::io;
use std::process::Stdio;
use std::time::Duration;

use rustix::time::{ClockId, Timespec, clock_settime};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};
use tokio::process::Command;
use tokio::sync::Mutex;
use tokio::time::timeout;

use crate::protocol::{Address, Response, Setup, read_message, write_message};

const READ_TIMEOUT: Duration = Duration::from_secs(10);

/// The address that was set last. After a restore, this still fits, because the system was saved with it.
static ADDRESS: Mutex<Option<Address>> = Mutex::const_new(None);

/// Answers one [`Setup`] request.
///
/// # Errors
/// Fails if the connection breaks or stays silent, or the request can't be understood.
pub async fn serve_setup<S: AsyncRead + AsyncWrite + Unpin>(mut stream: S) -> io::Result<()> {
    let (setup, _): (Setup, _) = timeout(READ_TIMEOUT, read_message(&mut stream)).await??;
    let mut current = ADDRESS.lock().await;
    // The server asks again if an answer takes long, and then closes this connection. An old request must not
    // undo a newer one.
    if timeout(Duration::ZERO, stream.read_u8()).await.is_ok() {
        return Ok(());
    }
    let response = match apply(&setup, &mut current).await {
        Ok(()) => Response::Written,
        Err(error) => Response::Error {
            kind: error.kind().into(),
            message: error.to_string(),
        },
    };
    write_message(&mut stream, &response, &[]).await
}

async fn apply(setup: &Setup, current: &mut Option<Address>) -> io::Result<()> {
    let too_large = |_| io::Error::from(io::ErrorKind::InvalidInput);
    let now = Timespec {
        tv_sec: i64::try_from(setup.now_ms / 1000).map_err(too_large)?,
        tv_nsec: i64::try_from(setup.now_ms % 1000 * 1_000_000).map_err(too_large)?,
    };
    clock_settime(ClockId::Realtime, now)?;
    if let Some(address) = &setup.address
        && current.as_ref() != Some(address)
    {
        *current = None;
        let guest = format!("{}/{}", address.guest, address.prefix);
        let gateway = address.gateway.to_string();
        // Removing the old address also removes the old route.
        ip(&["address", "flush", "dev", "eth0"]).await?;
        ip(&["address", "add", &guest, "dev", "eth0"]).await?;
        ip(&["route", "replace", "default", "via", &gateway]).await?;
        *current = Some(address.clone());
    }
    Ok(())
}

async fn ip(args: &[&str]) -> io::Result<()> {
    let output = Command::new("ip")
        .args(args)
        // This is root, so it only looks in folders that the sandbox user can't change.
        .env_clear()
        .env(
            "PATH",
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
        )
        .stdin(Stdio::null())
        .output()
        .await?;
    if output.status.success() {
        Ok(())
    } else {
        let error = String::from_utf8_lossy(&output.stderr);
        Err(io::Error::other(format!("ip: {}", error.trim())))
    }
}
