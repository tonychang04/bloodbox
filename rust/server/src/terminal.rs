//! Connects a WebSocket to a terminal in a sandbox.
//!
//! Binary messages carry what is typed and shown. The client sends its size as text, like
//! `{"cols":80,"rows":24}`. When the shell ends, the server closes the connection and gives the exit code
//! as the reason.

use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade, close_code};
use axum::response::Response;
use bloodbox_agent::protocol::{Size, TerminalFrame};
use futures_util::{Sink, SinkExt, StreamExt};
use tokio::io::{AsyncRead, AsyncWrite};

use crate::orchestrator::{Orchestrator, Stream};
use crate::sandboxes::{Error, Sandboxes};

const MAX_MESSAGE_BYTES: usize = 64 * 1024;

/// Opens the shell first, so problems are still ordinary HTTP errors.
pub(crate) async fn upgrade<O: Orchestrator>(
    socket: WebSocketUpgrade,
    sandboxes: &Sandboxes<O>,
    id: &str,
    size: Size,
) -> Result<Response, Error> {
    let shell = sandboxes.open_terminal(id, size).await?;
    Ok(socket
        .max_message_size(MAX_MESSAGE_BYTES)
        .on_upgrade(|socket| connect(socket, shell)))
}

async fn connect(socket: WebSocket, shell: Box<dyn Stream>) {
    let (mut to_client, from_client) = socket.split();
    let (from_shell, to_shell) = tokio::io::split(shell);
    // When one side ends, dropping the other one ends it too.
    let reason = tokio::select! {
        code = show(from_shell, &mut to_client) => match code {
            Some(Some(code)) => format!("exit code {code}"),
            Some(None) => "the shell was killed".into(),
            None => "the sandbox stopped answering".into(),
        },
        () = follow(from_client, to_shell) => return,
    };
    let close = CloseFrame {
        code: close_code::NORMAL,
        reason: reason.into(),
    };
    let _ = to_client.send(Message::Close(Some(close))).await;
}

/// Returns how the shell ended, or `None` if the connection broke.
async fn show(
    mut shell: impl AsyncRead + Unpin,
    client: &mut (impl Sink<Message> + Unpin),
) -> Option<Option<i32>> {
    loop {
        match TerminalFrame::read(&mut shell).await.ok()? {
            TerminalFrame::Data(bytes) => {
                client.send(Message::Binary(bytes.into())).await.ok()?;
            }
            TerminalFrame::Exit(code) => return Some(code),
            TerminalFrame::Resize(_) => return None,
        }
    }
}

/// Returns when the client leaves or sends something that makes no sense.
async fn follow(
    mut client: impl futures_util::Stream<Item = Result<Message, axum::Error>> + Unpin,
    mut shell: impl AsyncWrite + Unpin,
) {
    while let Some(Ok(message)) = client.next().await {
        let frame = match message {
            Message::Binary(bytes) => TerminalFrame::Data(bytes.to_vec()),
            Message::Text(text) => match serde_json::from_str::<Size>(&text) {
                Ok(size) => TerminalFrame::Resize(size),
                Err(_) => return,
            },
            Message::Ping(_) | Message::Pong(_) => continue,
            Message::Close(_) => return,
        };
        if frame.write(&mut shell).await.is_err() {
            return;
        }
    }
}
