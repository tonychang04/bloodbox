//! The `shell` command: connects this terminal to one in a sandbox.

use std::io::{self, IsTerminal, Write};
use std::process::ExitCode;
use std::time::Duration;

use bloodbox_agent::protocol::Size;
use futures_util::{SinkExt, StreamExt};
use rustix::termios::{OptionalActions, Termios, tcgetattr, tcgetwinsize, tcsetattr};
use tokio::io::AsyncReadExt;
use tokio::time::interval;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::{Error, Message};

/// Passes on every key, such as Ctrl-C, until it is dropped.
struct RawMode(Termios);

impl RawMode {
    fn enter() -> io::Result<Self> {
        let before = tcgetattr(io::stdin())?;
        let mut raw = before.clone();
        raw.make_raw();
        tcsetattr(io::stdin(), OptionalActions::Now, &raw)?;
        Ok(Self(before))
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        let _ = tcsetattr(io::stdin(), OptionalActions::Now, &self.0);
    }
}

fn size() -> Size {
    tcgetwinsize(io::stdout()).map_or(Size { cols: 80, rows: 24 }, |size| Size {
        cols: size.ws_col,
        rows: size.ws_row,
    })
}

/// Runs until the shell ends.
pub(crate) fn run(url: &str, key: &str, sandbox: &str) -> Result<ExitCode, String> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err("this needs a terminal. Use `bloodbox exec` in scripts".into());
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let reason = runtime.block_on(connect(url, key, sandbox));
    // A read from the keyboard can't be stopped, so don't wait for it.
    runtime.shutdown_background();
    let reason = reason?;
    let code: Option<u8> = reason
        .strip_prefix("exit code ")
        .and_then(|code| code.parse().ok());
    if code.is_none() {
        eprintln!("bloodbox: {reason}");
    }
    Ok(code.map_or(ExitCode::FAILURE, ExitCode::from))
}

/// Returns why the connection ended.
async fn connect(url: &str, key: &str, sandbox: &str) -> Result<String, String> {
    let mut shown = size();
    // `http` becomes `ws`, and `https` becomes `wss`.
    let address = url.replacen("http", "ws", 1);
    let address = format!(
        "{address}/v1{sandbox}/terminal?cols={}&rows={}",
        shown.cols, shown.rows
    );
    let mut request = address
        .into_client_request()
        .map_err(|error| format!("BLOODBOX_URL isn't valid: {error}"))?;
    let key = HeaderValue::from_str(&format!("Bearer {key}"))
        .map_err(|_| "BLOODBOX_API_KEY isn't valid")?;
    request.headers_mut().insert("Authorization", key);
    let (socket, _) = connect_async(request).await.map_err(explain)?;
    let (mut to_server, mut from_server) = socket.split();

    let _raw = RawMode::enter().map_err(|error| error.to_string())?;
    let mut keyboard = tokio::io::stdin();
    let mut typed = vec![0; 16 * 1024];
    let mut resized = interval(Duration::from_millis(500));
    loop {
        let message = tokio::select! {
            message = from_server.next() => match message {
                Some(Ok(Message::Binary(bytes))) => {
                    let mut stdout = io::stdout();
                    stdout
                        .write_all(&bytes)
                        .and_then(|()| stdout.flush())
                        .map_err(|error| error.to_string())?;
                    continue;
                }
                Some(Ok(Message::Close(Some(close)))) => return Ok(close.reason.to_string()),
                Some(Ok(Message::Close(None)) | Err(_)) | None => {
                    return Ok("the connection was lost".into());
                }
                Some(Ok(_)) => continue,
            },
            count = keyboard.read(&mut typed) => match count {
                Ok(count @ 1..) => Message::binary(typed[..count].to_vec()),
                _ => return Ok("the keyboard was closed".into()),
            },
            _ = resized.tick() => {
                let now = size();
                if now == shown {
                    continue;
                }
                shown = now;
                Message::text(serde_json::json!(now).to_string())
            }
        };
        to_server
            .send(message)
            .await
            .map_err(|error| format!("could not reach the server: {error}"))?;
    }
}

fn explain(error: Error) -> String {
    let Error::Http(response) = error else {
        return format!("could not reach the server: {error}");
    };
    let problem: serde_json::Value = response
        .body()
        .as_deref()
        .and_then(|body| serde_json::from_slice(body).ok())
        .unwrap_or_default();
    match problem["message"].as_str() {
        Some(message) => message.to_owned(),
        None => format!("the server answered {}", response.status()),
    }
}
